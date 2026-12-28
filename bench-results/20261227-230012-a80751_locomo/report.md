# MemHouse benchmark: locomo

Run `20261227-230012-a80751` · 2026-12-27 23:00 UTC · 2880 s wall time

| Setting | Value |
|---|---|
| MemHouse | 2.0.0-rc.3 |
| Embedder | `local:Xenova/bge-small-en-v1.5` |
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
| 1 | 67.1 [64.6–69.3] | 55.4 [52.9–57.9] | 67.1 [64.6–69.3] |
| 3 | 85.2 [83.3–86.9] | 74.1 [71.9–76.3] | 74.4 [72.5–76.1] |
| 5 | 90.4 [88.9–91.9] | 79.8 [77.6–81.8] | 76.7 [74.9–78.3] |
| 10 | 96.2 [95.1–97.1] | 87.2 [85.6–88.9] | 79.4 [77.9–80.8] |

**Round / turn level** (a round is relevant if it contains an evidence message)

| k | recall_any@k | recall_all@k | nDCG@k |
|---|---|---|---|
| 1 | 45.9 [43.4–48.3] | 36.3 [33.9–38.7] | 45.9 [43.4–48.3] |
| 3 | 65.0 [62.6–67.4] | 52.3 [49.9–54.9] | 54.3 [52.0–56.4] |
| 5 | 71.9 [69.7–74.2] | 58.9 [56.4–61.3] | 58.3 [56.1–60.3] |
| 10 | 79.7 [77.7–81.6] | 66.7 [64.3–68.9] | 63.0 [61.0–65.0] |
| 30 | 88.8 [87.3–90.4] | 75.7 [73.6–77.7] | 68.3 [66.5–70.2] |
| 50 | 92.6 [91.3–93.9] | 80.8 [78.8–82.7] | 70.8 [69.0–72.6] |

**By question type**

| Type | n | session/recall_all@5 | session/recall_all@10 | QA accuracy |
|---|---|---|---|---|
| multi-hop | 282 | 37.2 [31.6–42.9] | 55.3 [49.6–61.3] | 81.9 [77.0–86.5] |
| open-domain | 92 | 47.8 [38.0–57.6] | 63.0 [53.3–71.7] | 67.7 [57.3–77.1] |
| single-hop | 841 | 92.7 [91.1–94.5] | 97.5 [96.4–98.6] | 87.9 [85.5–90.2] |
| temporal | 321 | 92.2 [89.1–95.0] | 95.3 [92.8–97.5] | 79.4 [74.8–83.5] |

## Answer accuracy (LLM judge)

**83.8 [81.9–85.5]** over 1540 questions, judged by `openai:openai/gpt-4o-mini` with the benchmark's judging protocol.

## With summaries of the stored rounds (consolidation)

315 summaries of 5573 rounds (24 not usable, 0 failed calls), $0.0209. 309 rounds had none: too few were left for one, or theirs was not usable. The same questions, asked before and after:

| | without | with |
|---|---|---|
| session/recall_all@5 | 79.8 [77.6–81.8] | 80.9 [78.8–82.8] |
| session/recall_all@10 | 87.2 [85.6–88.9] | 88.2 [86.5–89.7] |
| session/ndcg@10 | 79.4 [77.9–80.8] | 80.1 [78.6–81.5] |
| **QA accuracy** | 83.8 [81.9–85.5] | 88.1 [86.4–89.7] |

The answer model was given a summary for 1540 of 1540 questions. Change: **+4.3** points [+2.8 to +5.9]; 44 right only without summaries, 110 only with them. Two identical runs differ by themselves (docs/benchmarks.md).

Answers and judgements with summaries cost $0.95.

## Background enrichment (async LLM fact extraction)

| Metric | Value |
|---|---|
| Model | `openai:qwen/qwen3.7-flash@openrouter.ai` |
| Jobs (one per ingested session) | 272 (272 LLM calls, 0 from cache, 0 skipped as too short, 0 failed) |
| Facts stored | 2371 |
| Tiers | rules only (skipped) 0 · small model 272 · large model 0 (0.0% of the sessions a model read; 0 more held back by the cap) |
| Extraction calls per round | 0.046 needed (272 extractions, one per session and tier, over 5881 rounds); 272 made in this run, the rest from the cache |
| Extraction confidence | mean 0.76; below 0.5: 0 · below 0.6: 3 · below 0.7: 43 sessions of 272 |
| Tokens | 660619 prompt + 157658 completion |
| **Cost** | **$0.0403** ($0.000148 per LLM call; 272 of 272 calls priced by the provider) |
| LLM call latency | p50 4121 · p95 7941 · p99 9696 ms |
| Lag, ingest to facts searchable | p50 49.4 s · p95 104.1 s |
| Recall while jobs were still pending (does not wait) | p50 51 · p95 74 ms over 10 recalls, 218 jobs pending |

## LLM usage and cost

| Role | Model | Calls | Prompt tokens | Completion tokens | Cost (USD) | Cost source | Retries | Call latency p50 / p95 / p99 |
|---|---|---|---|---|---|---|---|---|
| answer | `openai:openai/gpt-4o-mini` | 1540 | 4305546 | 130009 | 0.7210 | reported by provider | 0 | 1498 / 2692 / 3724 ms |
| judge | `openai:openai/gpt-4o-mini` | 1540 | 337849 | 3080 | 0.0525 | reported by provider | 0 | 796 / 1079 / 1915 ms |
| **total** | | 3080 | 4643395 | 133089 | **0.7735** | | | |

Per question: 2796 prompt + 84 completion tokens to the answer model, $0.00050 in all.

**Latency with and without the external LLM call** (the judge is benchmark-only and excluded):

| | p50 | p95 | p99 |
|---|---|---|---|
| Memory recall only (local, no external call) | 53 ms | 61 ms | 65 ms |
| Answer-model call alone (network + provider) | 1498 ms | 2692 ms | 3724 ms |
| Recall + answer (what an agent waits for) | 1545 ms | 2737 ms | 3778 ms |

## Latency and throughput

| Metric | Value |
|---|---|
| Recall (end to end: query embedding + one SQL statement per probe) | p50 52.7 ms · p95 60.8 ms · p99 65.1 ms · n=1540 |
| — of which SQL hybrid search (Postgres) | p50 4.8 ms · p95 8.2 ms · p99 9.3 ms |
| — of which query embedding (CPU, shared with concurrent ingest) | p50 44.3 ms · p95 50.4 ms |
| Ingest | 5882 rounds, 75 rounds/s with 4 workers (includes embedding on CPU, cache hits for repeated sessions) |

## Reference: published answer accuracy on locomo

Mostly vendor-reported, with different answer and judge models; use for orientation only.

| System | Accuracy % | Models | Reported by |
|---|---|---|---|
| **MemHouse (this run)** | **83.8** | openai:openai/gpt-4o-mini | this tool |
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

