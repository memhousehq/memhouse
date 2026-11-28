# MemHouse benchmark: longmemeval-s — refresh-tr-w0_3

Run `20261128-033122-07da81` · 2026-11-28 03:31 UTC · 28 s wall time

| Setting | Value |
|---|---|
| MemHouse | 2.0.0-rc.2 |
| Embedder | `local:Qdrant/bge-small-en-v1.5-onnx-Q` |
| Reranker | off |
| Retrieval | hybrid (RRF k=60, keyword w=1, vector w=1, 100 candidates per retriever) |
| Query analysis | window w=0.3, top 0 +0, sub-query w=0 |
| Selection | limit=all stride=1 offset=0 types=temporal-reasoning |
| Host | macos aarch64 · 8 CPU threads · embeddings on CPU |

## Retrieval quality

133 questions, 127 scored against ground-truth evidence (abstention / adversarial questions are not scored for retrieval). Values are percentages with 95% bootstrap confidence intervals.

**Session level** (rounds collapsed to their sessions, LongMemEval definition)

| k | recall_any@k | recall_all@k | nDCG@k |
|---|---|---|---|
| 1 | 89.0 [83.5–94.5] | 10.2 [5.5–15.7] | 89.0 [83.5–94.5] |
| 3 | 92.9 [88.2–96.9] | 73.2 [65.4–80.3] | 85.8 [80.5–90.7] |
| 5 | 97.6 [94.5–100.0] | 81.9 [74.8–88.2] | 88.4 [84.1–92.4] |
| 10 | 99.2 [97.6–100.0] | 89.8 [84.3–94.5] | 90.0 [86.3–93.4] |

**Round / turn level** (a round is relevant if it contains an evidence message)

| k | recall_any@k | recall_all@k | nDCG@k |
|---|---|---|---|
| 1 | 52.0 [44.1–60.6] | 7.9 [3.9–12.6] | 52.0 [44.1–60.6] |
| 3 | 79.5 [72.4–85.8] | 41.7 [33.1–49.6] | 56.6 [50.4–62.7] |
| 5 | 88.2 [82.7–93.7] | 64.6 [55.9–72.4] | 64.1 [58.3–69.8] |
| 10 | 95.3 [91.3–98.4] | 83.5 [77.2–89.8] | 69.5 [64.6–74.3] |
| 30 | 97.6 [94.5–100.0] | 96.1 [92.9–99.2] | 71.8 [67.5–76.2] |
| 50 | 98.4 [96.1–100.0] | 98.4 [96.1–100.0] | 72.2 [67.9–76.5] |

**By question type**

| Type | n | session/recall_all@5 | session/recall_all@10 | QA accuracy |
|---|---|---|---|---|
| temporal-reasoning | 127 | 81.9 [74.8–88.2] | 89.8 [84.3–94.5] | – |

## Latency and throughput

| Metric | Value |
|---|---|
| Recall (end to end: query embedding + one SQL statement per probe) | p50 35.9 ms · p95 46.6 ms · p99 54.9 ms · n=133 |
| — of which SQL hybrid search (Postgres) | p50 12.7 ms · p95 19.5 ms · p99 23.6 ms |
| — of which query embedding (CPU, shared with concurrent ingest) | p50 19.2 ms · p95 26.0 ms |
| Ingest | 33017 rounds, 1267 rounds/s with 4 workers (includes embedding on CPU, cache hits for repeated sessions) |

## Reference: published retrieval results

From the LongMemEval paper (Table 9). These were measured on **LongMemEval_M** (~500 sessions per question); compare against MemHouse runs on the same split. The paper's "Recall@k" is compared here with MemHouse's recall_all@k (the stricter of the two definitions in the reference code).

| System | Granularity | R@5 | nDCG@5 | R@10 | nDCG@10 |
|---|---|---|---|---|---|
| **MemHouse (this run, longmemeval-s)** | session | **81.9** | **88.4** | **89.8** | **90.0** |
| **MemHouse (this run, longmemeval-s)** | round | **64.6** | **64.1** | **83.5** | **69.5** |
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

