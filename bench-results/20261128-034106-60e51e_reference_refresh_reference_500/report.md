# MemHouse benchmark: reference — refresh-reference-500

Run `20261128-034106-60e51e` · 2026-11-28 03:41 UTC · 276 s wall time

| Setting | Value |
|---|---|
| MemHouse | 2.0.0-rc.2 |
| Embedder | `local:Qdrant/bge-small-en-v1.5-onnx-Q` |
| Reranker | off |
| Retrieval | hybrid (RRF k=60, keyword w=1, vector w=1, 100 candidates per retriever) |
| Query analysis | window w=0.15, top 3 +1, sub-query w=0 |
| Selection | limit=all stride=1 offset=0 types=all |
| Host | macos aarch64 · 8 CPU threads · embeddings on CPU |

## Evaluation suite `synth-personal-7-500`

Synthetic personal timelines: 500 conversations from seed 7 (memhouse bench synth --profile personal --seed 7 --conversations 500).

500 conversations, 8511 turns, replayed under policy `gov-3b434d14ac4d` in 276.1 s (suite hash `67bf27a1859e`). Percentages with 95% bootstrap intervals over conversations.

| | Precision | Recall | F1 | Scored |
|---|---|---|---|---|
| Storage | 95.1 [94.5–95.7] | 99.7 [99.5–99.9] | 97.3 [97.0–97.7] | 10289 facts at checkpoints, 10793 records |
| Retrieval | 95.8 [95.1–96.5] | 99.5 [99.2–99.7] | 97.6 [97.2–98.1] | 7196 questions, top 5 |

| Rate | Value | Scored |
|---|---|---|
| Stale facts returned | 14.4 [12.6–16.1] | 476 of 3296 questions about a corrected fact |
| Contamination | 0.0 [0.0–0.0] | 0 of 4399 plans and guesses committed |

Storage precision: of the scored records committed and valid at a checkpoint, the part that are current facts. Storage recall: of the current facts, the part stored. Retrieval precision: the first hit is the current fact; recall: it is in the top 5.

