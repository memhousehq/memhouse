# MemHouse benchmark: longmemeval-s — g38b-abs-v3b

Run `20261128-104334-92cf58` · 2026-11-28 10:43 UTC · 509 s wall time

| Setting | Value |
|---|---|
| MemHouse | 2.0.0-rc.2 |
| Embedder | `local:Qdrant/bge-small-en-v1.5-onnx-Q` |
| Reranker | off |
| Retrieval | hybrid (RRF k=60, keyword w=1, vector w=1, 100 candidates per retriever) |
| Query analysis | window w=0.15, top 3 +1, sub-query w=0 |
| Selection | limit=all stride=1 offset=0 types=all |
| Answer model | `openai:openai/gpt-4o` (top 10 rounds + facts from `qwen/qwen3.7-flash`, answer prompt v3) |
| Judge model | `openai:openai/gpt-4o` |
| Host | macos aarch64 · 8 CPU threads · embeddings on CPU |

## Retrieval quality

30 questions, 0 scored against ground-truth evidence (abstention / adversarial questions are not scored for retrieval). Values are percentages with 95% bootstrap confidence intervals.

**By question type**

| Type | n | round/recall_all@10 | round/recall_all@50 | QA accuracy |
|---|---|---|---|---|
| abstention | 30 | – | – | 73.3 [56.7–90.0] |

## Answer accuracy (LLM judge)

**73.3 [56.7–90.0]** over 30 questions, judged by `openai:openai/gpt-4o` with the benchmark's judging protocol.

## Background enrichment (async LLM fact extraction)

| Metric | Value |
|---|---|
| Model | `openai:qwen/qwen3.7-flash@openrouter.ai` |
| Jobs (one per ingested session) | 1447 (1125 LLM calls, 307 from cache, 15 skipped as too short, 0 failed) |
| Facts stored | 6073 |
| Tiers | rules only (skipped) 15 · small model 1432 · large model 0 (0.0% of the sessions a model read; 0 more held back by the cap) |
| Extraction calls per round | 0.188 needed (1432 extractions, one per session and tier, over 7621 rounds); 1125 made in this run, the rest from the cache |
| Extraction confidence | mean 0.73; below 0.5: 415 · below 0.6: 418 · below 0.7: 435 sessions of 1432 |
| Tokens | 1851655 prompt + 270738 completion |
| **Cost** | **$0.0907** ($0.000081 per LLM call; 1125 of 1125 calls priced by the provider) |
| LLM call latency | p50 1912 · p95 5554 · p99 7316 ms |
| Lag, ingest to facts searchable | p50 43.9 s · p95 112.1 s |
| Recall while jobs were still pending (does not wait) | p50 34 · p95 58 ms over 30 recalls, 1222 jobs pending |

## LLM usage and cost

| Role | Model | Calls | Prompt tokens | Completion tokens | Cost (USD) | Cost source | Retries | Call latency p50 / p95 / p99 |
|---|---|---|---|---|---|---|---|---|
| answer | `openai:openai/gpt-4o` | 30 | 179962 | 2452 | 0.4744 | reported by provider | 0 | 1167 / 1897 / 2306 ms |
| judge | `openai:openai/gpt-4o` | 30 | 6012 | 55 | 0.0156 | reported by provider | 0 | 587 / 736 / 819 ms |
| **total** | | 60 | 185974 | 2507 | **0.4900** | | | |

Per question: 5999 prompt + 82 completion tokens to the answer model, $0.01633 in all.

**Latency with and without the external LLM call** (the judge is benchmark-only and excluded):

| | p50 | p95 | p99 |
|---|---|---|---|
| Memory recall only (local, no external call) | 45 ms | 66 ms | 72 ms |
| Answer-model call alone (network + provider) | 1167 ms | 1897 ms | 2306 ms |
| Recall + answer (what an agent waits for) | 1202 ms | 1962 ms | 2345 ms |

## Latency and throughput

| Metric | Value |
|---|---|
| Recall (end to end: query embedding + one SQL statement per probe) | p50 45.0 ms · p95 65.6 ms · p99 71.6 ms · n=30 |
| — of which SQL hybrid search (Postgres) | p50 15.8 ms · p95 28.4 ms · p99 32.9 ms |
| — of which query embedding (CPU, shared with concurrent ingest) | p50 22.1 ms · p95 36.9 ms |
| Ingest | 7624 rounds, 1980 rounds/s with 6 workers (includes embedding on CPU, cache hits for repeated sessions) |

## Reference: published answer accuracy on longmemeval-s

Mostly vendor-reported, with different answer and judge models; use for orientation only.

| System | Accuracy % | Models | Reported by |
|---|---|---|---|
| **MemHouse (this run)** | **73.3** | openai:openai/gpt-4o | this tool |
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

