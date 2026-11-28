# MemHouse benchmark: locomo — g38b-qa-2

Run `20261128-080354-a23363` · 2026-11-28 08:03 UTC · 1533 s wall time

| Setting | Value |
|---|---|
| MemHouse | 2.0.0-rc.2 |
| Embedder | `local:Qdrant/bge-small-en-v1.5-onnx-Q` |
| Reranker | off |
| Retrieval | hybrid (RRF k=60, keyword w=1, vector w=1, 100 candidates per retriever) |
| Query analysis | window w=0.15, top 3 +1, sub-query w=0 |
| Selection | limit=all stride=1 offset=0 types=all |
| Answer model | `openai:openai/gpt-4o-mini` (top 10 rounds + facts from `qwen/qwen3.7-flash`, answer prompt v3) |
| Judge model | `openai:openai/gpt-4o-mini` |
| Host | macos aarch64 · 8 CPU threads · embeddings on CPU |

## Retrieval quality

1540 questions, 1536 scored against ground-truth evidence (abstention / adversarial questions are not scored for retrieval). Values are percentages with 95% bootstrap confidence intervals.

**Session level** (rounds collapsed to their sessions, LongMemEval definition)

| k | recall_any@k | recall_all@k | nDCG@k |
|---|---|---|---|
| 1 | 68.1 [65.8–70.3] | 56.4 [54.0–58.9] | 68.1 [65.8–70.3] |
| 3 | 86.3 [84.6–88.0] | 74.9 [72.7–77.1] | 75.3 [73.5–77.0] |
| 5 | 91.6 [90.2–93.0] | 80.7 [78.6–82.7] | 77.8 [76.1–79.4] |
| 10 | 96.7 [95.8–97.5] | 88.0 [86.4–89.6] | 80.3 [78.9–81.7] |

**Round / turn level** (a round is relevant if it contains an evidence message)

| k | recall_any@k | recall_all@k | nDCG@k |
|---|---|---|---|
| 1 | 46.4 [43.8–48.8] | 36.8 [34.3–39.2] | 46.4 [43.8–48.8] |
| 3 | 64.5 [62.2–67.0] | 52.5 [49.9–55.1] | 54.3 [52.0–56.6] |
| 5 | 71.9 [69.7–74.3] | 58.5 [56.1–60.9] | 58.3 [56.1–60.5] |
| 10 | 79.6 [77.5–81.6] | 66.0 [63.7–68.3] | 62.8 [60.7–64.8] |
| 30 | 88.8 [87.2–90.4] | 75.1 [72.9–77.2] | 68.1 [66.2–69.9] |
| 50 | 92.4 [91.1–93.8] | 80.9 [78.9–82.8] | 70.5 [68.7–72.2] |

**By question type**

| Type | n | session/recall_all@5 | session/recall_all@10 | QA accuracy |
|---|---|---|---|---|
| multi-hop | 282 | 37.6 [32.3–43.3] | 58.2 [52.5–63.8] | 83.0 [78.4–87.2] |
| open-domain | 92 | 51.1 [41.3–60.9] | 59.8 [50.0–69.6] | 70.8 [61.5–80.2] |
| single-hop | 841 | 94.3 [92.7–96.0] | 98.3 [97.5–99.2] | 89.8 [87.8–91.8] |
| temporal | 321 | 91.6 [88.5–94.4] | 95.3 [92.8–97.5] | 80.4 [76.0–84.4] |

## Answer accuracy (LLM judge)

**85.4 [83.7–87.1]** over 1540 questions, judged by `openai:openai/gpt-4o-mini` with the benchmark's judging protocol.

## Background enrichment (async LLM fact extraction)

| Metric | Value |
|---|---|
| Model | `openai:qwen/qwen3.7-flash@openrouter.ai` |
| Jobs (one per ingested session) | 272 (272 LLM calls, 0 from cache, 0 skipped as too short, 0 failed) |
| Facts stored | 2566 |
| Tiers | rules only (skipped) 0 · small model 272 · large model 0 (0.0% of the sessions a model read; 0 more held back by the cap) |
| Extraction calls per round | 0.046 needed (272 extractions, one per session and tier, over 5881 rounds); 272 made in this run, the rest from the cache |
| Extraction confidence | mean 0.77; below 0.5: 0 · below 0.6: 1 · below 0.7: 34 sessions of 272 |
| Tokens | 516054 prompt + 157584 completion |
| **Cost** | **$0.0360** ($0.000132 per LLM call; 272 of 272 calls priced by the provider) |
| LLM call latency | p50 4422 · p95 8299 · p99 9835 ms |
| Lag, ingest to facts searchable | p50 68.7 s · p95 141.9 s |
| Recall while jobs were still pending (does not wait) | p50 30 · p95 42 ms over 10 recalls, 272 jobs pending |

## LLM usage and cost

| Role | Model | Calls | Prompt tokens | Completion tokens | Cost (USD) | Cost source | Retries | Call latency p50 / p95 / p99 |
|---|---|---|---|---|---|---|---|---|
| answer | `openai:openai/gpt-4o-mini` | 1540 | 4160098 | 103675 | 0.6848 | reported by provider | 0 | 1739 / 3502 / 5336 ms |
| judge | `openai:openai/gpt-4o-mini` | 1540 | 311260 | 3080 | 0.0485 | reported by provider | 0 | 575 / 764 / 1260 ms |
| **total** | | 3080 | 4471358 | 106755 | **0.7333** | | | |

Per question: 2701 prompt + 67 completion tokens to the answer model, $0.00048 in all.

**Latency with and without the external LLM call** (the judge is benchmark-only and excluded):

| | p50 | p95 | p99 |
|---|---|---|---|
| Memory recall only (local, no external call) | 54 ms | 69 ms | 76 ms |
| Answer-model call alone (network + provider) | 1739 ms | 3502 ms | 5336 ms |
| Recall + answer (what an agent waits for) | 1792 ms | 3550 ms | 5409 ms |

## Latency and throughput

| Metric | Value |
|---|---|
| Recall (end to end: query embedding + one SQL statement per probe) | p50 54.3 ms · p95 69.0 ms · p99 75.9 ms · n=1540 |
| — of which SQL hybrid search (Postgres) | p50 18.4 ms · p95 27.8 ms · p99 32.1 ms |
| — of which query embedding (CPU, shared with concurrent ingest) | p50 32.6 ms · p95 39.0 ms |
| Ingest | 5882 rounds, 5066 rounds/s with 4 workers (includes embedding on CPU, cache hits for repeated sessions) |

## Reference: published answer accuracy on locomo

Mostly vendor-reported, with different answer and judge models; use for orientation only.

| System | Accuracy % | Models | Reported by |
|---|---|---|---|
| **MemHouse (this run)** | **85.4** | openai:openai/gpt-4o-mini | this tool |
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

