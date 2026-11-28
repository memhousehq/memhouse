# MemHouse benchmark: locomo — g38-final-locomo

Run `20261128-153149-8d9d72` · 2026-11-28 15:31 UTC · 21 s wall time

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
| 1 | 65.8 [63.3–68.2] | 54.9 [52.3–57.4] | 65.8 [63.3–68.2] |
| 3 | 84.4 [82.4–86.2] | 72.8 [70.6–74.9] | 73.2 [71.2–75.0] |
| 5 | 90.1 [88.6–91.5] | 78.8 [76.9–80.9] | 75.7 [74.0–77.4] |
| 10 | 96.0 [95.1–97.0] | 87.6 [86.0–89.2] | 78.7 [77.1–80.1] |

**Round / turn level** (a round is relevant if it contains an evidence message)

| k | recall_any@k | recall_all@k | nDCG@k |
|---|---|---|---|
| 1 | 36.1 [33.7–38.5] | 28.6 [26.4–30.9] | 36.1 [33.7–38.5] |
| 3 | 55.9 [53.3–58.4] | 45.1 [42.5–47.6] | 44.4 [42.1–46.5] |
| 5 | 63.7 [61.3–66.1] | 51.6 [49.0–54.0] | 47.2 [45.1–49.3] |
| 10 | 72.2 [69.9–74.3] | 59.2 [56.8–61.7] | 50.1 [48.1–52.0] |
| 30 | 82.8 [80.9–84.6] | 69.9 [67.6–72.1] | 53.0 [51.2–54.9] |
| 50 | 88.8 [87.2–90.3] | 76.5 [74.3–78.5] | 54.5 [52.7–56.2] |

**By question type**

| Type | n | session/recall_all@5 | session/recall_all@10 | QA accuracy |
|---|---|---|---|---|
| multi-hop | 282 | 35.8 [30.1–41.5] | 57.1 [51.1–63.1] | – |
| open-domain | 92 | 46.7 [37.0–56.5] | 62.0 [52.2–71.7] | – |
| single-hop | 841 | 93.6 [92.0–95.2] | 97.7 [96.8–98.7] | – |
| temporal | 321 | 87.2 [83.5–90.7] | 95.3 [92.8–97.5] | – |

## Latency and throughput

| Metric | Value |
|---|---|
| Recall (end to end: query embedding + one SQL statement per probe) | p50 40.3 ms · p95 55.1 ms · p99 66.8 ms · n=1540 |
| — of which SQL hybrid search (Postgres) | p50 12.1 ms · p95 21.3 ms · p99 26.8 ms |
| — of which query embedding (CPU, shared with concurrent ingest) | p50 26.7 ms · p95 35.9 ms |
| Ingest | 5882 rounds, 2412 rounds/s with 4 workers (includes embedding on CPU, cache hits for repeated sessions) |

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

