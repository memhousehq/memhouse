# MemHouse benchmark: locomo — refresh-qa

Run `20261128-042844-19c6b3` · 2026-11-28 04:28 UTC · 1145 s wall time

| Setting | Value |
|---|---|
| MemHouse | 2.0.0-rc.2 |
| Embedder | `local:Qdrant/bge-small-en-v1.5-onnx-Q` |
| Reranker | off |
| Retrieval | hybrid (RRF k=60, keyword w=1, vector w=1, 100 candidates per retriever) |
| Query analysis | window w=0.15, top 3 +1, sub-query w=0 |
| Selection | limit=all stride=1 offset=0 types=all |
| Answer model | `openai:openai/gpt-4o-mini` (top 10 rounds + facts from `qwen/qwen3.7-flash`, answer prompt v2) |
| Judge model | `openai:openai/gpt-4o-mini` |
| Host | macos aarch64 · 8 CPU threads · embeddings on CPU |

## Retrieval quality

1540 questions, 1536 scored against ground-truth evidence (abstention / adversarial questions are not scored for retrieval). Values are percentages with 95% bootstrap confidence intervals.

**Session level** (rounds collapsed to their sessions, LongMemEval definition)

| k | recall_any@k | recall_all@k | nDCG@k |
|---|---|---|---|
| 1 | 66.6 [64.3–68.9] | 54.7 [52.3–57.2] | 66.6 [64.3–68.9] |
| 3 | 85.0 [83.1–86.7] | 73.6 [71.4–75.8] | 73.8 [72.0–75.6] |
| 5 | 90.6 [89.0–91.9] | 79.4 [77.3–81.4] | 76.3 [74.7–78.0] |
| 10 | 96.1 [95.1–97.1] | 87.4 [85.6–88.9] | 79.1 [77.6–80.5] |

**Round / turn level** (a round is relevant if it contains an evidence message)

| k | recall_any@k | recall_all@k | nDCG@k |
|---|---|---|---|
| 1 | 45.9 [43.5–48.4] | 36.1 [33.7–38.4] | 45.9 [43.5–48.4] |
| 3 | 63.5 [61.1–66.0] | 50.7 [48.3–53.3] | 53.3 [51.1–55.6] |
| 5 | 70.3 [68.1–72.7] | 57.2 [54.8–59.6] | 57.4 [55.2–59.6] |
| 10 | 79.0 [77.0–81.1] | 65.6 [63.3–67.9] | 61.9 [59.9–64.0] |
| 30 | 88.0 [86.4–89.6] | 75.0 [72.9–77.1] | 67.4 [65.4–69.3] |
| 50 | 92.1 [90.8–93.4] | 80.6 [78.6–82.5] | 69.7 [67.9–71.6] |

**By question type**

| Type | n | session/recall_all@5 | session/recall_all@10 | QA accuracy |
|---|---|---|---|---|
| multi-hop | 282 | 36.5 [30.9–41.8] | 57.4 [51.4–63.1] | 75.9 [70.9–80.9] |
| open-domain | 92 | 47.8 [38.0–58.7] | 60.9 [50.0–70.7] | 67.7 [58.3–77.1] |
| single-hop | 841 | 93.3 [91.8–95.1] | 97.5 [96.4–98.6] | 89.2 [87.0–91.2] |
| temporal | 321 | 89.4 [86.0–92.5] | 94.7 [92.2–97.2] | 73.5 [68.5–78.2] |

## Answer accuracy (LLM judge)

**82.1 [80.2–84.0]** over 1540 questions, judged by `openai:openai/gpt-4o-mini` with the benchmark's judging protocol.

## Background enrichment (async LLM fact extraction)

| Metric | Value |
|---|---|
| Model | `openai:qwen/qwen3.7-flash@openrouter.ai` |
| Jobs (one per ingested session) | 272 (0 LLM calls, 272 from cache, 0 skipped as too short, 0 failed) |
| Facts stored | 2559 |
| Tiers | rules only (skipped) 0 · small model 272 · large model 0 (0.0% of the sessions a model read; 0 more held back by the cap) |
| Extraction calls per round | 0.046 needed (272 extractions, one per session and tier, over 5881 rounds); 0 made in this run, the rest from the cache |
| Extraction confidence | mean 0.79; below 0.5: 0 · below 0.6: 3 · below 0.7: 18 sessions of 272 |
| Tokens | 0 prompt + 0 completion |
| **Cost** | **$0.0000** ($0.000000 per LLM call; 0 of 0 calls priced by the provider) |
| LLM call latency | p50 0 · p95 0 · p99 0 ms |
| Lag, ingest to facts searchable | p50 0.4 s · p95 0.8 s |
| Recall while jobs were still pending (does not wait) | p50 36 · p95 52 ms over 10 recalls, 178 jobs pending |

## LLM usage and cost

| Role | Model | Calls | Prompt tokens | Completion tokens | Cost (USD) | Cost source | Retries | Call latency p50 / p95 / p99 |
|---|---|---|---|---|---|---|---|---|
| answer | `openai:openai/gpt-4o-mini` | 1540 | 3770133 | 138585 | 0.6479 | reported by provider | 0 | 1705 / 3782 / 5014 ms |
| judge | `openai:openai/gpt-4o-mini` | 1540 | 346404 | 3080 | 0.0538 | reported by provider | 0 | 571 / 752 / 884 ms |
| **total** | | 3080 | 4116537 | 141665 | **0.7017** | | | |

Per question: 2448 prompt + 90 completion tokens to the answer model, $0.00046 in all.

**Latency with and without the external LLM call** (the judge is benchmark-only and excluded):

| | p50 | p95 | p99 |
|---|---|---|---|
| Memory recall only (local, no external call) | 60 ms | 76 ms | 82 ms |
| Answer-model call alone (network + provider) | 1705 ms | 3782 ms | 5014 ms |
| Recall + answer (what an agent waits for) | 1761 ms | 3842 ms | 5077 ms |

## Latency and throughput

| Metric | Value |
|---|---|
| Recall (end to end: query embedding + one SQL statement per probe) | p50 60.1 ms · p95 75.6 ms · p99 81.6 ms · n=1540 |
| — of which SQL hybrid search (Postgres) | p50 22.0 ms · p95 35.0 ms · p99 39.9 ms |
| — of which query embedding (CPU, shared with concurrent ingest) | p50 34.3 ms · p95 38.9 ms |
| Ingest | 5882 rounds, 4449 rounds/s with 4 workers (includes embedding on CPU, cache hits for repeated sessions) |

## Reference: published answer accuracy on locomo

Mostly vendor-reported, with different answer and judge models; use for orientation only.

| System | Accuracy % | Models | Reported by |
|---|---|---|---|
| **MemHouse (this run)** | **82.1** | openai:openai/gpt-4o-mini | this tool |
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

