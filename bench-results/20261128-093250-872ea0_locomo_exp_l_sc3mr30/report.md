# MemHouse benchmark: locomo — exp-l-sc3mr30

Run `20261128-093250-872ea0` · 2026-11-28 09:32 UTC · 20 s wall time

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
| 1 | 65.7 [63.2–68.1] | 54.8 [52.1–57.3] | 65.7 [63.2–68.1] |
| 3 | 84.2 [82.2–86.0] | 72.7 [70.4–74.9] | 73.1 [71.0–74.9] |
| 5 | 89.9 [88.4–91.4] | 78.7 [76.7–80.7] | 75.6 [73.8–77.3] |
| 10 | 95.8 [94.9–96.8] | 87.5 [85.9–89.1] | 78.6 [77.0–80.0] |

**Round / turn level** (a round is relevant if it contains an evidence message)

| k | recall_any@k | recall_all@k | nDCG@k |
|---|---|---|---|
| 1 | 36.2 [33.7–38.5] | 28.6 [26.4–30.9] | 36.2 [33.7–38.5] |
| 3 | 56.0 [53.4–58.5] | 45.2 [42.6–47.7] | 44.4 [42.2–46.6] |
| 5 | 63.7 [61.2–66.1] | 51.5 [49.0–54.0] | 47.2 [45.0–49.3] |
| 10 | 72.1 [69.8–74.3] | 59.2 [56.7–61.7] | 50.1 [48.0–52.0] |
| 30 | 82.8 [80.9–84.6] | 69.9 [67.6–72.1] | 53.0 [51.2–54.9] |
| 50 | 88.8 [87.2–90.3] | 76.5 [74.3–78.5] | 54.5 [52.7–56.3] |

**By question type**

| Type | n | session/recall_all@5 | session/recall_all@10 | QA accuracy |
|---|---|---|---|---|
| multi-hop | 282 | 35.8 [30.1–41.5] | 57.1 [51.1–63.1] | – |
| open-domain | 92 | 47.8 [38.0–57.6] | 63.0 [53.3–72.8] | – |
| single-hop | 841 | 93.5 [91.8–95.1] | 97.6 [96.6–98.6] | – |
| temporal | 321 | 86.6 [82.9–90.3] | 94.7 [92.2–97.2] | – |

## Latency and throughput

| Metric | Value |
|---|---|
| Recall (end to end: query embedding + one SQL statement per probe) | p50 39.7 ms · p95 52.3 ms · p99 60.7 ms · n=1540 |
| — of which SQL hybrid search (Postgres) | p50 11.9 ms · p95 20.5 ms · p99 26.5 ms |
| — of which query embedding (CPU, shared with concurrent ingest) | p50 26.4 ms · p95 34.5 ms |
| Ingest | 5882 rounds, 2493 rounds/s with 4 workers (includes embedding on CPU, cache hits for repeated sessions) |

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

