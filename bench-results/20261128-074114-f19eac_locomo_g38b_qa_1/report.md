# MemHouse benchmark: locomo — g38b-qa-1

Run `20261128-074114-f19eac` · 2026-11-28 07:41 UTC · 1069 s wall time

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
| 1 | 68.4 [66.0–70.6] | 56.4 [54.1–58.9] | 68.4 [66.0–70.6] |
| 3 | 86.5 [84.7–88.1] | 74.5 [72.3–76.7] | 75.5 [73.7–77.2] |
| 5 | 91.1 [89.7–92.5] | 80.2 [78.2–82.2] | 77.7 [76.0–79.3] |
| 10 | 96.5 [95.6–97.3] | 88.0 [86.2–89.6] | 80.4 [78.9–81.8] |

**Round / turn level** (a round is relevant if it contains an evidence message)

| k | recall_any@k | recall_all@k | nDCG@k |
|---|---|---|---|
| 1 | 49.0 [46.5–51.4] | 38.8 [36.5–41.2] | 49.0 [46.5–51.4] |
| 3 | 67.6 [65.3–70.1] | 53.9 [51.4–56.4] | 57.1 [54.9–59.3] |
| 5 | 73.2 [71.1–75.5] | 59.9 [57.6–62.4] | 61.0 [59.0–63.1] |
| 10 | 82.0 [80.0–84.0] | 68.4 [66.1–70.8] | 65.9 [63.9–67.9] |
| 30 | 89.8 [88.3–91.3] | 76.5 [74.3–78.6] | 70.8 [69.0–72.7] |
| 50 | 92.8 [91.6–94.1] | 81.8 [79.8–83.6] | 73.3 [71.7–75.1] |

**By question type**

| Type | n | session/recall_all@5 | session/recall_all@10 | QA accuracy |
|---|---|---|---|---|
| multi-hop | 282 | 37.6 [31.6–43.6] | 58.2 [52.5–64.2] | 81.2 [76.2–86.2] |
| open-domain | 92 | 47.8 [38.0–57.6] | 63.0 [53.3–72.8] | 61.5 [52.1–71.9] |
| single-hop | 841 | 93.9 [92.4–95.5] | 97.5 [96.4–98.6] | 89.5 [87.4–91.4] |
| temporal | 321 | 91.0 [87.5–94.1] | 96.3 [94.1–98.1] | 78.8 [74.5–83.2] |

## Answer accuracy (LLM judge)

**84.0 [82.3–85.8]** over 1540 questions, judged by `openai:openai/gpt-4o-mini` with the benchmark's judging protocol.

## Background enrichment (async LLM fact extraction)

| Metric | Value |
|---|---|
| Model | `openai:qwen/qwen3.7-flash@openrouter.ai` |
| Jobs (one per ingested session) | 272 (0 LLM calls, 272 from cache, 0 skipped as too short, 0 failed) |
| Facts stored | 2568 |
| Tiers | rules only (skipped) 0 · small model 272 · large model 0 (0.0% of the sessions a model read; 0 more held back by the cap) |
| Extraction calls per round | 0.046 needed (272 extractions, one per session and tier, over 5881 rounds); 0 made in this run, the rest from the cache |
| Extraction confidence | mean 0.76; below 0.5: 0 · below 0.6: 2 · below 0.7: 49 sessions of 272 |
| Tokens | 0 prompt + 0 completion |
| **Cost** | **$0.0000** ($0.000000 per LLM call; 0 of 0 calls priced by the provider) |
| LLM call latency | p50 0 · p95 0 · p99 0 ms |
| Lag, ingest to facts searchable | p50 0.4 s · p95 0.9 s |
| Recall while jobs were still pending (does not wait) | p50 32 · p95 42 ms over 10 recalls, 183 jobs pending |

## LLM usage and cost

| Role | Model | Calls | Prompt tokens | Completion tokens | Cost (USD) | Cost source | Retries | Call latency p50 / p95 / p99 |
|---|---|---|---|---|---|---|---|---|
| answer | `openai:openai/gpt-4o-mini` | 1540 | 4055652 | 104969 | 0.6701 | reported by provider | 0 | 1608 / 3009 / 4217 ms |
| judge | `openai:openai/gpt-4o-mini` | 1540 | 312550 | 3080 | 0.0487 | reported by provider | 0 | 567 / 736 / 909 ms |
| **total** | | 3080 | 4368202 | 108049 | **0.7189** | | | |

Per question: 2634 prompt + 68 completion tokens to the answer model, $0.00047 in all.

**Latency with and without the external LLM call** (the judge is benchmark-only and excluded):

| | p50 | p95 | p99 |
|---|---|---|---|
| Memory recall only (local, no external call) | 56 ms | 69 ms | 77 ms |
| Answer-model call alone (network + provider) | 1608 ms | 3009 ms | 4217 ms |
| Recall + answer (what an agent waits for) | 1664 ms | 3065 ms | 4271 ms |

## Latency and throughput

| Metric | Value |
|---|---|
| Recall (end to end: query embedding + one SQL statement per probe) | p50 55.7 ms · p95 69.1 ms · p99 76.7 ms · n=1540 |
| — of which SQL hybrid search (Postgres) | p50 18.7 ms · p95 27.5 ms · p99 32.4 ms |
| — of which query embedding (CPU, shared with concurrent ingest) | p50 33.4 ms · p95 39.0 ms |
| Ingest | 5882 rounds, 4426 rounds/s with 4 workers (includes embedding on CPU, cache hits for repeated sessions) |

## Reference: published answer accuracy on locomo

Mostly vendor-reported, with different answer and judge models; use for orientation only.

| System | Accuracy % | Models | Reported by |
|---|---|---|---|
| **MemHouse (this run)** | **84.0** | openai:openai/gpt-4o-mini | this tool |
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

