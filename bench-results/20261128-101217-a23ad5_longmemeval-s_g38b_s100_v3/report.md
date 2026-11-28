# MemHouse benchmark: longmemeval-s — g38b-s100-v3

Run `20261128-101217-a23ad5` · 2026-11-28 10:12 UTC · 1719 s wall time

| Setting | Value |
|---|---|
| MemHouse | 2.0.0-rc.2 |
| Embedder | `local:Qdrant/bge-small-en-v1.5-onnx-Q` |
| Reranker | off |
| Retrieval | hybrid (RRF k=60, keyword w=1, vector w=1, 100 candidates per retriever) |
| Query analysis | window w=0.15, top 3 +1, sub-query w=0 |
| Selection | limit=all stride=5 offset=0 types=all |
| Answer model | `openai:openai/gpt-4o` (top 10 rounds + facts from `qwen/qwen3.7-flash`, answer prompt v3) |
| Judge model | `openai:openai/gpt-4o` |
| Host | macos aarch64 · 8 CPU threads · embeddings on CPU |

## Retrieval quality

100 questions, 94 scored against ground-truth evidence (abstention / adversarial questions are not scored for retrieval). Values are percentages with 95% bootstrap confidence intervals.

**Session level** (rounds collapsed to their sessions, LongMemEval definition)

| k | recall_any@k | recall_all@k | nDCG@k |
|---|---|---|---|
| 1 | 93.6 [88.3–97.9] | 31.9 [22.3–41.5] | 93.6 [88.3–97.9] |
| 3 | 98.9 [96.8–100.0] | 84.0 [76.6–91.5] | 93.7 [89.9–97.0] |
| 5 | 100.0 [100.0–100.0] | 91.5 [85.1–96.8] | 94.5 [91.6–97.1] |
| 10 | 100.0 [100.0–100.0] | 92.6 [87.2–97.9] | 94.8 [92.0–97.3] |

**Round / turn level** (a round is relevant if it contains an evidence message)

| k | recall_any@k | recall_all@k | nDCG@k |
|---|---|---|---|
| 1 | 69.1 [59.6–77.7] | 26.6 [18.1–36.2] | 69.1 [59.6–77.7] |
| 3 | 85.1 [77.7–92.6] | 54.3 [43.6–64.9] | 73.1 [65.4–80.3] |
| 5 | 95.7 [91.5–98.9] | 64.9 [55.3–74.5] | 80.6 [74.5–86.3] |
| 10 | 96.8 [92.6–100.0] | 87.2 [80.9–93.6] | 87.8 [82.8–92.5] |
| 30 | 98.9 [96.8–100.0] | 94.7 [90.4–98.9] | 90.9 [86.7–94.9] |
| 50 | 100.0 [100.0–100.0] | 98.9 [96.8–100.0] | 92.3 [88.5–95.7] |

**By question type**

| Type | n | session/recall_all@5 | session/recall_all@10 | QA accuracy |
|---|---|---|---|---|
| knowledge-update | 14 | 100.0 [100.0–100.0] | 100.0 [100.0–100.0] | 85.7 [64.3–100.0] |
| multi-session | 25 | 92.0 [80.0–100.0] | 96.0 [88.0–100.0] | 72.0 [52.0–88.0] |
| single-session-assistant | 11 | 100.0 [100.0–100.0] | 100.0 [100.0–100.0] | 100.0 [100.0–100.0] |
| single-session-preference | 6 | 100.0 [100.0–100.0] | 100.0 [100.0–100.0] | 50.0 [16.7–83.3] |
| single-session-user | 13 | 100.0 [100.0–100.0] | 100.0 [100.0–100.0] | 92.3 [76.9–100.0] |
| temporal-reasoning | 25 | 76.0 [60.0–92.0] | 76.0 [60.0–92.0] | 88.0 [72.0–100.0] |
| abstention | 6 | – | – | 50.0 [16.7–83.3] |

## Answer accuracy (LLM judge)

**81.0 [73.0–88.0]** over 100 questions, judged by `openai:openai/gpt-4o` with the benchmark's judging protocol.

## Background enrichment (async LLM fact extraction)

| Metric | Value |
|---|---|
| Model | `openai:qwen/qwen3.7-flash@openrouter.ai` |
| Jobs (one per ingested session) | 4742 (3851 LLM calls, 847 from cache, 44 skipped as too short, 1 failed) |
| Facts stored | 20530 |
| Tiers | rules only (skipped) 44 · small model 4698 · large model 0 (0.0% of the sessions a model read; 0 more held back by the cap) |
| Extraction calls per round | 0.190 needed (4698 extractions, one per session and tier, over 24704 rounds); 3851 made in this run, the rest from the cache |
| Extraction confidence | mean 0.72; below 0.5: 1340 · below 0.6: 1350 · below 0.7: 1398 sessions of 4698 |
| Tokens | 6390317 prompt + 949729 completion |
| **Cost** | **$0.3151** ($0.000082 per LLM call; 3851 of 3851 calls priced by the provider) |
| LLM call latency | p50 2113 · p95 5805 · p99 8126 ms |
| Lag, ingest to facts searchable | p50 47.0 s · p95 114.8 s |
| Recall while jobs were still pending (does not wait) | p50 37 · p95 54 ms over 100 recalls, 4140 jobs pending |

## LLM usage and cost

| Role | Model | Calls | Prompt tokens | Completion tokens | Cost (USD) | Cost source | Retries | Call latency p50 / p95 / p99 |
|---|---|---|---|---|---|---|---|---|
| answer | `openai:openai/gpt-4o` | 100 | 599130 | 10090 | 1.5987 | reported by provider | 0 | 1323 / 2518 / 2842 ms |
| judge | `openai:openai/gpt-4o` | 100 | 23464 | 168 | 0.0603 | reported by provider | 0 | 588 / 714 / 776 ms |
| **total** | | 200 | 622594 | 10258 | **1.6591** | | | |

Per question: 5991 prompt + 101 completion tokens to the answer model, $0.01659 in all.

**Latency with and without the external LLM call** (the judge is benchmark-only and excluded):

| | p50 | p95 | p99 |
|---|---|---|---|
| Memory recall only (local, no external call) | 42 ms | 65 ms | 82 ms |
| Answer-model call alone (network + provider) | 1323 ms | 2518 ms | 2842 ms |
| Recall + answer (what an agent waits for) | 1363 ms | 2576 ms | 2881 ms |

## Latency and throughput

| Metric | Value |
|---|---|
| Recall (end to end: query embedding + one SQL statement per probe) | p50 41.9 ms · p95 65.4 ms · p99 82.3 ms · n=100 |
| — of which SQL hybrid search (Postgres) | p50 14.8 ms · p95 26.7 ms · p99 32.3 ms |
| — of which query embedding (CPU, shared with concurrent ingest) | p50 20.5 ms · p95 36.7 ms |
| Ingest | 24726 rounds, 2346 rounds/s with 6 workers (includes embedding on CPU, cache hits for repeated sessions) |

## Reference: published retrieval results

From the LongMemEval paper (Table 9). These were measured on **LongMemEval_M** (~500 sessions per question); compare against MemHouse runs on the same split. The paper's "Recall@k" is compared here with MemHouse's recall_all@k (the stricter of the two definitions in the reference code).

| System | Granularity | R@5 | nDCG@5 | R@10 | nDCG@10 |
|---|---|---|---|---|---|
| **MemHouse (this run, longmemeval-s)** | session | **91.5** | **94.5** | **92.6** | **94.8** |
| **MemHouse (this run, longmemeval-s)** | round | **64.9** | **80.6** | **87.2** | **87.8** |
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
| **MemHouse (this run)** | **81.0** | openai:openai/gpt-4o | this tool |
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

