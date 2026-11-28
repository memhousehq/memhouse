# MemHouse benchmark: longmemeval-s — exp-s-sc3mr30

Run `20261128-093310-57952b` · 2026-11-28 09:33 UTC · 113 s wall time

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
| 1 | 90.9 [88.3–93.4] | 32.1 [27.9–36.6] | 90.9 [88.3–93.4] |
| 3 | 97.7 [96.2–98.9] | 83.8 [80.6–87.2] | 92.2 [90.4–94.0] |
| 5 | 98.9 [97.9–99.8] | 91.7 [89.1–94.0] | 93.3 [91.8–94.9] |
| 10 | 99.8 [99.4–100.0] | 97.2 [95.7–98.7] | 94.5 [93.2–95.8] |

**Round / turn level** (a round is relevant if it contains an evidence message)

| k | recall_any@k | recall_all@k | nDCG@k |
|---|---|---|---|
| 1 | 57.4 [53.2–61.9] | 22.1 [18.5–26.0] | 57.4 [53.2–61.9] |
| 3 | 85.3 [82.1–88.3] | 52.3 [48.1–57.0] | 63.7 [60.6–66.8] |
| 5 | 92.3 [89.8–94.7] | 70.9 [66.8–75.3] | 70.0 [67.3–72.8] |
| 10 | 96.8 [95.1–98.3] | 84.5 [81.1–87.9] | 74.0 [71.6–76.5] |
| 30 | 98.9 [97.9–99.8] | 94.7 [92.6–96.8] | 75.9 [73.8–78.1] |
| 50 | 99.6 [98.9–100.0] | 96.8 [95.1–98.3] | 76.3 [74.2–78.4] |

**By question type**

| Type | n | session/recall_all@5 | session/recall_all@10 | QA accuracy |
|---|---|---|---|---|
| knowledge-update | 72 | 100.0 [100.0–100.0] | 100.0 [100.0–100.0] | – |
| multi-session | 121 | 86.0 [79.3–91.7] | 96.7 [93.4–99.2] | – |
| single-session-assistant | 56 | 100.0 [100.0–100.0] | 100.0 [100.0–100.0] | – |
| single-session-preference | 30 | 96.7 [90.0–100.0] | 100.0 [100.0–100.0] | – |
| single-session-user | 64 | 100.0 [100.0–100.0] | 100.0 [100.0–100.0] | – |
| temporal-reasoning | 127 | 83.5 [77.2–89.0] | 92.9 [88.2–96.9] | – |

## Latency and throughput

| Metric | Value |
|---|---|
| Recall (end to end: query embedding + one SQL statement per probe) | p50 36.9 ms · p95 47.6 ms · p99 54.7 ms · n=500 |
| — of which SQL hybrid search (Postgres) | p50 12.5 ms · p95 20.6 ms · p99 23.6 ms |
| — of which query embedding (CPU, shared with concurrent ingest) | p50 18.7 ms · p95 26.5 ms |
| Ingest | 124286 rounds, 1173 rounds/s with 4 workers (includes embedding on CPU, cache hits for repeated sessions) |

## Reference: published retrieval results

From the LongMemEval paper (Table 9). These were measured on **LongMemEval_M** (~500 sessions per question); compare against MemHouse runs on the same split. The paper's "Recall@k" is compared here with MemHouse's recall_all@k (the stricter of the two definitions in the reference code).

| System | Granularity | R@5 | nDCG@5 | R@10 | nDCG@10 |
|---|---|---|---|---|---|
| **MemHouse (this run, longmemeval-s)** | session | **91.7** | **93.3** | **97.2** | **94.5** |
| **MemHouse (this run, longmemeval-s)** | round | **70.9** | **70.0** | **84.5** | **74.0** |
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

