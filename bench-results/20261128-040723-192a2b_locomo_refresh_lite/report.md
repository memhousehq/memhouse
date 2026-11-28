# MemHouse benchmark: locomo — refresh-lite

Run `20261128-040723-192a2b` · 2026-11-28 04:07 UTC · 75 s wall time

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

1540 questions, 1536 scored against ground-truth evidence (abstention / adversarial questions are not scored for retrieval). Values are percentages with 95% bootstrap confidence intervals.

**Session level** (rounds collapsed to their sessions, LongMemEval definition)

| k | recall_any@k | recall_all@k | nDCG@k |
|---|---|---|---|
| 1 | 64.8 [62.3–67.1] | 54.0 [51.4–56.4] | 64.8 [62.3–67.1] |
| 3 | 84.0 [82.1–85.8] | 72.5 [70.1–74.6] | 72.6 [70.7–74.5] |
| 5 | 89.6 [88.1–91.1] | 78.3 [76.2–80.3] | 75.1 [73.4–76.8] |
| 10 | 96.2 [95.2–97.1] | 87.9 [86.3–89.5] | 78.3 [76.8–79.7] |

**Round / turn level** (a round is relevant if it contains an evidence message)

| k | recall_any@k | recall_all@k | nDCG@k |
|---|---|---|---|
| 1 | 35.2 [32.7–37.4] | 27.9 [25.8–30.1] | 35.2 [32.7–37.4] |
| 3 | 54.9 [52.5–57.4] | 44.3 [41.8–46.7] | 43.6 [41.5–45.7] |
| 5 | 62.4 [59.9–64.8] | 50.7 [48.1–53.0] | 46.3 [44.3–48.4] |
| 10 | 72.0 [69.7–74.3] | 59.2 [56.8–61.7] | 49.5 [47.5–51.5] |
| 30 | 82.5 [80.4–84.4] | 69.4 [67.0–71.7] | 52.4 [50.6–54.3] |
| 50 | 88.5 [86.8–90.0] | 76.0 [73.8–78.0] | 53.9 [52.1–55.7] |

**By question type**

| Type | n | session/recall_all@5 | session/recall_all@10 | QA accuracy |
|---|---|---|---|---|
| multi-hop | 282 | 35.1 [29.8–40.8] | 57.4 [51.4–63.5] | – |
| open-domain | 92 | 48.9 [39.1–58.7] | 65.2 [55.4–75.0] | – |
| single-hop | 841 | 93.0 [91.1–94.6] | 97.7 [96.7–98.7] | – |
| temporal | 321 | 86.3 [82.6–90.0] | 95.3 [92.8–97.5] | – |

## Latency and throughput

| Metric | Value |
|---|---|
| Recall (end to end: query embedding + one SQL statement per probe) | p50 34.1 ms · p95 44.0 ms · p99 48.6 ms · n=1540 |
| — of which SQL hybrid search (Postgres) | p50 4.4 ms · p95 9.8 ms · p99 12.3 ms |
| — of which query embedding (CPU, shared with concurrent ingest) | p50 28.5 ms · p95 36.0 ms |
| Ingest | 5882 rounds, 108 rounds/s with 4 workers (includes embedding on CPU, cache hits for repeated sessions) |

## Reference: published answer accuracy on locomo

Mostly vendor-reported, with different answer and judge models; use for orientation only.

| System | Accuracy % | Models | Reported by |
|---|---|---|---|
| OpenAI memory | 52.9 | GPT-4o-mini | [Mem0 paper](https://arxiv.org/abs/2504.19413) |
| LangMem | 58.1 | GPT-4o-mini | [Mem0 paper](https://arxiv.org/abs/2504.19413) |
| Best plain RAG | 61.0 | GPT-4o-mini | [Mem0 paper](https://arxiv.org/abs/2504.19413) |
| Mem0 (2025 paper) | 66.9 | GPT-4o-mini | [vendor](https://arxiv.org/abs/2504.19413) |
| Full context | 72.9 | GPT-4o-mini | [Mem0 paper](https://arxiv.org/abs/2504.19413) |
| Letta (filesystem) | 74.0 | GPT-4o-mini | [vendor](https://www.letta.com/blog/benchmarking-ai-agent-memory) |
| Zep (disputed: Mem0 measured 66.0) | 75.1 | GPT-4o-mini | [vendor](https://www.getzep.com/blog/lies-damn-lies-statistics-is-mem0-really-sota-in-agent-memory/) |
| MemOS | 75.8 | GPT-4o-mini | [vendor](https://huggingface.co/datasets/MemTensor/MemOS_eval_result) |
| Hindsight | 83.2 | GPT-OSS-20B answer, GPT-OSS-120B judge | [vendor](https://arxiv.org/abs/2512.12818) |
| EverMemOS | 92.3 | GPT-4.1-mini | [vendor](https://www.evermind.ai/blogs/everos-hits-sota-performance-on-locomo) |

Published search latencies (Mem0 paper, LoCoMo, hosted services incl. network): Mem0 p50 148 / p95 200 ms; Mem0 graph p50 476 / p95 657 ms; Zep (measured by Mem0) p50 513 / p95 778 ms; A-Mem p50 668 / p95 1485 ms; LangMem p50 17990 / p95 59820 ms.

