# MemHouse benchmark: longmemeval-s — g38-final-lme-s-qa

Run `20261128-124553-5770b1` · 2026-11-28 12:45 UTC · 6017 s wall time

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

500 questions, 470 scored against ground-truth evidence (abstention / adversarial questions are not scored for retrieval). Values are percentages with 95% bootstrap confidence intervals.

**Session level** (rounds collapsed to their sessions, LongMemEval definition)

| k | recall_any@k | recall_all@k | nDCG@k |
|---|---|---|---|
| 1 | 92.8 [90.4–95.1] | 32.8 [28.7–36.8] | 92.8 [90.4–95.1] |
| 3 | 98.7 [97.7–99.6] | 84.7 [81.5–87.7] | 93.3 [91.8–94.9] |
| 5 | 99.4 [98.5–100.0] | 92.1 [89.8–94.5] | 94.4 [93.0–95.8] |
| 10 | 99.8 [99.4–100.0] | 97.0 [95.5–98.3] | 95.3 [94.1–96.5] |

**Round / turn level** (a round is relevant if it contains an evidence message)

| k | recall_any@k | recall_all@k | nDCG@k |
|---|---|---|---|
| 1 | 66.0 [61.9–70.2] | 25.5 [21.9–29.6] | 66.0 [61.9–70.2] |
| 3 | 87.2 [84.0–90.4] | 52.8 [48.3–57.0] | 72.4 [69.3–75.6] |
| 5 | 93.6 [91.3–95.7] | 70.0 [66.0–74.3] | 79.8 [77.0–82.5] |
| 10 | 97.0 [95.5–98.5] | 86.4 [83.2–89.4] | 86.7 [84.5–88.9] |
| 30 | 98.9 [97.9–99.8] | 95.3 [93.4–97.0] | 91.6 [89.8–93.2] |
| 50 | 99.6 [98.9–100.0] | 97.4 [96.0–98.7] | 92.7 [91.1–94.2] |

**By question type**

| Type | n | session/recall_all@5 | session/recall_all@10 | QA accuracy |
|---|---|---|---|---|
| knowledge-update | 72 | 100.0 [100.0–100.0] | 100.0 [100.0–100.0] | 100.0 [100.0–100.0] |
| multi-session | 121 | 86.8 [80.2–92.6] | 96.7 [93.4–99.2] | 73.6 [66.1–81.0] |
| single-session-assistant | 56 | 100.0 [100.0–100.0] | 100.0 [100.0–100.0] | 100.0 [100.0–100.0] |
| single-session-preference | 30 | 96.7 [90.0–100.0] | 100.0 [100.0–100.0] | 83.3 [70.0–96.7] |
| single-session-user | 64 | 100.0 [100.0–100.0] | 100.0 [100.0–100.0] | 92.2 [85.9–98.4] |
| temporal-reasoning | 127 | 84.3 [78.0–90.6] | 92.1 [87.4–96.1] | 92.1 [86.6–96.1] |
| abstention | 30 | – | – | 83.3 [70.0–96.7] |

## Answer accuracy (LLM judge)

**88.6 [85.8–91.2]** over 500 questions, judged by `openai:openai/gpt-4o` with the benchmark's judging protocol.

## Background enrichment (async LLM fact extraction)

| Metric | Value |
|---|---|
| Model | `openai:qwen/qwen3.7-flash@openrouter.ai` |
| Jobs (one per ingested session) | 23838 (14344 LLM calls, 9320 from cache, 174 skipped as too short, 2 failed) |
| Facts stored | 100095 |
| Tiers | rules only (skipped) 174 · small model 23664 · large model 0 (0.0% of the sessions a model read; 0 more held back by the cap) |
| Extraction calls per round | 0.191 needed (23664 extractions, one per session and tier, over 124199 rounds); 14344 made in this run, the rest from the cache |
| Extraction confidence | mean 0.72; below 0.5: 6818 · below 0.6: 6871 · below 0.7: 7134 sessions of 23664 |
| Tokens | 23662822 prompt + 3356068 completion |
| **Cost** | **$1.1462** ($0.000080 per LLM call; 14344 of 14344 calls priced by the provider) |
| LLM call latency | p50 1890 · p95 5466 · p99 7479 ms |
| Lag, ingest to facts searchable | p50 22.2 s · p95 104.7 s |
| Recall while jobs were still pending (does not wait) | p50 37 · p95 51 ms over 500 recalls, 17520 jobs pending |

## LLM usage and cost

| Role | Model | Calls | Prompt tokens | Completion tokens | Cost (USD) | Cost source | Retries | Call latency p50 / p95 / p99 |
|---|---|---|---|---|---|---|---|---|
| answer | `openai:openai/gpt-4o` | 500 | 3063902 | 48355 | 8.1433 | reported by provider | 0 | 1111 / 2154 / 3022 ms |
| judge | `openai:openai/gpt-4o` | 500 | 115685 | 862 | 0.2978 | reported by provider | 0 | 583 / 717 / 901 ms |
| **total** | | 1000 | 3179587 | 49217 | **8.4411** | | | |

Per question: 6128 prompt + 97 completion tokens to the answer model, $0.01688 in all.

**Latency with and without the external LLM call** (the judge is benchmark-only and excluded):

| | p50 | p95 | p99 |
|---|---|---|---|
| Memory recall only (local, no external call) | 43 ms | 70 ms | 89 ms |
| Answer-model call alone (network + provider) | 1111 ms | 2154 ms | 3022 ms |
| Recall + answer (what an agent waits for) | 1156 ms | 2197 ms | 3061 ms |

## Latency and throughput

| Metric | Value |
|---|---|
| Recall (end to end: query embedding + one SQL statement per probe) | p50 42.7 ms · p95 69.6 ms · p99 88.7 ms · n=500 |
| — of which SQL hybrid search (Postgres) | p50 14.9 ms · p95 27.6 ms · p99 45.4 ms |
| — of which query embedding (CPU, shared with concurrent ingest) | p50 20.9 ms · p95 36.5 ms |
| Ingest | 124286 rounds, 2305 rounds/s with 6 workers (includes embedding on CPU, cache hits for repeated sessions) |

## Reference: published retrieval results

From the LongMemEval paper (Table 9). These were measured on **LongMemEval_M** (~500 sessions per question); compare against MemHouse runs on the same split. The paper's "Recall@k" is compared here with MemHouse's recall_all@k (the stricter of the two definitions in the reference code).

| System | Granularity | R@5 | nDCG@5 | R@10 | nDCG@10 |
|---|---|---|---|---|---|
| **MemHouse (this run, longmemeval-s)** | session | **92.1** | **94.4** | **97.0** | **95.3** |
| **MemHouse (this run, longmemeval-s)** | round | **70.0** | **79.8** | **86.4** | **86.7** |
| BM25 | session | 63.4 | 51.6 | 71.0 | 54.0 |
| Contriever | session | 72.3 | 63.4 | 82.3 | 66.3 |
| Stella V5 1.5B | session | 72.0 | 59.4 | 79.4 | 61.5 |
| Contriever + fact keys (LLM-extracted) | session | 76.2 | 63.2 | 86.2 | 65.8 |
| Stella V5 1.5B + fact keys (LLM-extracted) | session | 73.2 | 52.0 | 86.2 | 55.2 |
| BM25 | round | 47.2 | 35.2 | 53.8 | 37.2 |
| Contriever | round | 58.9 | 45.4 | 74.7 | 49.5 |
| Stella V5 1.5B | round | 66.0 | 49.8 | 78.4 | 52.8 |
| Stella V5 1.5B + fact keys (LLM-extracted) | round | 64.4 | 49.8 | 78.4 | 53.6 |

## Reference: published answer accuracy on longmemeval-s

Mostly vendor-reported, with different answer and judge models; use for orientation only.

| System | Accuracy % | Models | Reported by |
|---|---|---|---|
| **MemHouse (this run)** | **88.6** | openai:openai/gpt-4o | this tool |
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

