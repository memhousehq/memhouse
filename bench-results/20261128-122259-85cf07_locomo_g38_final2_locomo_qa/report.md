# MemHouse benchmark: locomo — g38-final2-locomo-qa

Run `20261128-122259-85cf07` · 2026-11-28 12:22 UTC · 1208 s wall time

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
| 1 | 68.0 [65.7–70.2] | 56.4 [54.0–58.9] | 68.0 [65.7–70.2] |
| 3 | 86.4 [84.6–88.1] | 74.8 [72.5–77.0] | 75.3 [73.5–77.1] |
| 5 | 91.8 [90.4–93.2] | 80.9 [78.8–82.9] | 77.8 [76.1–79.4] |
| 10 | 96.8 [95.9–97.7] | 88.1 [86.4–89.8] | 80.4 [78.9–81.8] |

**Round / turn level** (a round is relevant if it contains an evidence message)

| k | recall_any@k | recall_all@k | nDCG@k |
|---|---|---|---|
| 1 | 46.4 [43.9–49.0] | 36.8 [34.4–39.1] | 46.4 [43.9–49.0] |
| 3 | 64.6 [62.3–67.1] | 52.5 [50.1–55.1] | 54.3 [52.2–56.6] |
| 5 | 72.1 [69.9–74.3] | 58.5 [56.1–61.0] | 58.4 [56.3–60.5] |
| 10 | 79.6 [77.5–81.6] | 66.1 [63.8–68.5] | 62.8 [60.8–64.9] |
| 30 | 88.9 [87.2–90.4] | 74.9 [72.8–77.1] | 68.1 [66.2–69.9] |
| 50 | 92.4 [91.0–93.7] | 80.9 [78.8–82.7] | 70.5 [68.8–72.3] |

**By question type**

| Type | n | session/recall_all@5 | session/recall_all@10 | QA accuracy |
|---|---|---|---|---|
| multi-hop | 282 | 38.3 [33.0–44.3] | 58.2 [52.5–64.2] | 79.1 [74.5–83.7] |
| open-domain | 92 | 52.2 [42.4–62.0] | 60.9 [50.0–70.7] | 66.7 [57.3–77.1] |
| single-hop | 841 | 94.3 [92.7–95.7] | 98.3 [97.5–99.2] | 86.6 [84.3–88.7] |
| temporal | 321 | 91.6 [88.5–94.4] | 95.3 [92.8–97.5] | 78.2 [73.8–82.6] |

## Answer accuracy (LLM judge)

**82.2 [80.2–84.0]** over 1540 questions, judged by `openai:openai/gpt-4o-mini` with the benchmark's judging protocol.

## Background enrichment (async LLM fact extraction)

| Metric | Value |
|---|---|
| Model | `openai:qwen/qwen3.7-flash@openrouter.ai` |
| Jobs (one per ingested session) | 272 (0 LLM calls, 272 from cache, 0 skipped as too short, 0 failed) |
| Facts stored | 2566 |
| Tiers | rules only (skipped) 0 · small model 272 · large model 0 (0.0% of the sessions a model read; 0 more held back by the cap) |
| Extraction calls per round | 0.046 needed (272 extractions, one per session and tier, over 5881 rounds); 0 made in this run, the rest from the cache |
| Extraction confidence | mean 0.77; below 0.5: 0 · below 0.6: 1 · below 0.7: 34 sessions of 272 |
| Tokens | 0 prompt + 0 completion |
| **Cost** | **$0.0000** ($0.000000 per LLM call; 0 of 0 calls priced by the provider) |
| LLM call latency | p50 0 · p95 0 · p99 0 ms |
| Lag, ingest to facts searchable | p50 0.4 s · p95 0.9 s |
| Recall while jobs were still pending (does not wait) | p50 29 · p95 55 ms over 10 recalls, 175 jobs pending |

## LLM usage and cost

| Role | Model | Calls | Prompt tokens | Completion tokens | Cost (USD) | Cost source | Retries | Call latency p50 / p95 / p99 |
|---|---|---|---|---|---|---|---|---|
| answer | `openai:openai/gpt-4o-mini` | 1540 | 4295292 | 125195 | 0.7175 | reported by provider | 0 | 1735 / 4022 / 6006 ms |
| judge | `openai:openai/gpt-4o-mini` | 1540 | 333034 | 3080 | 0.0518 | reported by provider | 0 | 586 / 771 / 1024 ms |
| **total** | | 3080 | 4628326 | 128275 | **0.7693** | | | |

Per question: 2789 prompt + 81 completion tokens to the answer model, $0.00050 in all.

**Latency with and without the external LLM call** (the judge is benchmark-only and excluded):

| | p50 | p95 | p99 |
|---|---|---|---|
| Memory recall only (local, no external call) | 52 ms | 68 ms | 77 ms |
| Answer-model call alone (network + provider) | 1735 ms | 4022 ms | 6006 ms |
| Recall + answer (what an agent waits for) | 1787 ms | 4093 ms | 6063 ms |

## Latency and throughput

| Metric | Value |
|---|---|
| Recall (end to end: query embedding + one SQL statement per probe) | p50 52.2 ms · p95 67.8 ms · p99 77.4 ms · n=1540 |
| — of which SQL hybrid search (Postgres) | p50 18.4 ms · p95 27.6 ms · p99 32.6 ms |
| — of which query embedding (CPU, shared with concurrent ingest) | p50 29.9 ms · p95 38.6 ms |
| Ingest | 5882 rounds, 4168 rounds/s with 4 workers (includes embedding on CPU, cache hits for repeated sessions) |

## Reference: published answer accuracy on locomo

Mostly vendor-reported, with different answer and judge models; use for orientation only.

| System | Accuracy % | Models | Reported by |
|---|---|---|---|
| **MemHouse (this run)** | **82.2** | openai:openai/gpt-4o-mini | this tool |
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

