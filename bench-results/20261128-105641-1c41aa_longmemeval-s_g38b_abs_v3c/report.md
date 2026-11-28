# MemHouse benchmark: longmemeval-s — g38b-abs-v3c

Run `20261128-105641-1c41aa` · 2026-11-28 10:56 UTC · 20 s wall time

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
| abstention | 30 | – | – | 93.3 [83.3–100.0] |

## Answer accuracy (LLM judge)

**93.3 [83.3–100.0]** over 30 questions, judged by `openai:openai/gpt-4o` with the benchmark's judging protocol.

## Background enrichment (async LLM fact extraction)

| Metric | Value |
|---|---|
| Model | `openai:qwen/qwen3.7-flash@openrouter.ai` |
| Jobs (one per ingested session) | 1447 (0 LLM calls, 1432 from cache, 15 skipped as too short, 0 failed) |
| Facts stored | 6073 |
| Tiers | rules only (skipped) 15 · small model 1432 · large model 0 (0.0% of the sessions a model read; 0 more held back by the cap) |
| Extraction calls per round | 0.188 needed (1432 extractions, one per session and tier, over 7621 rounds); 0 made in this run, the rest from the cache |
| Extraction confidence | mean 0.73; below 0.5: 415 · below 0.6: 418 · below 0.7: 435 sessions of 1432 |
| Tokens | 0 prompt + 0 completion |
| **Cost** | **$0.0000** ($0.000000 per LLM call; 0 of 0 calls priced by the provider) |
| LLM call latency | p50 0 · p95 0 · p99 0 ms |
| Lag, ingest to facts searchable | p50 0.2 s · p95 0.5 s |
| Recall while jobs were still pending (does not wait) | p50 46 · p95 71 ms over 30 recalls, 317 jobs pending |

## LLM usage and cost

| Role | Model | Calls | Prompt tokens | Completion tokens | Cost (USD) | Cost source | Retries | Call latency p50 / p95 / p99 |
|---|---|---|---|---|---|---|---|---|
| answer | `openai:openai/gpt-4o` | 30 | 180742 | 2714 | 0.4790 | reported by provider | 0 | 1330 / 1863 / 2185 ms |
| judge | `openai:openai/gpt-4o` | 30 | 6278 | 52 | 0.0162 | reported by provider | 0 | 557 / 728 / 761 ms |
| **total** | | 60 | 187020 | 2766 | **0.4952** | | | |

Per question: 6025 prompt + 90 completion tokens to the answer model, $0.01651 in all.

**Latency with and without the external LLM call** (the judge is benchmark-only and excluded):

| | p50 | p95 | p99 |
|---|---|---|---|
| Memory recall only (local, no external call) | 39 ms | 53 ms | 62 ms |
| Answer-model call alone (network + provider) | 1330 ms | 1863 ms | 2185 ms |
| Recall + answer (what an agent waits for) | 1365 ms | 1896 ms | 2218 ms |

## Latency and throughput

| Metric | Value |
|---|---|
| Recall (end to end: query embedding + one SQL statement per probe) | p50 38.9 ms · p95 52.5 ms · p99 62.3 ms · n=30 |
| — of which SQL hybrid search (Postgres) | p50 13.7 ms · p95 24.2 ms · p99 29.8 ms |
| — of which query embedding (CPU, shared with concurrent ingest) | p50 19.6 ms · p95 25.6 ms |
| Ingest | 7624 rounds, 1010 rounds/s with 6 workers (includes embedding on CPU, cache hits for repeated sessions) |

## Reference: published answer accuracy on longmemeval-s

Mostly vendor-reported, with different answer and judge models; use for orientation only.

| System | Accuracy % | Models | Reported by |
|---|---|---|---|
| **MemHouse (this run)** | **93.3** | openai:openai/gpt-4o | this tool |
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

