# MemHouse benchmark: personal — refresh-lite-personal

Run `20261128-040839-80be50` · 2026-11-28 04:08 UTC · 3 s wall time

| Setting | Value |
|---|---|
| MemHouse | 2.0.0-rc.2 |
| Embedder | `local:Qdrant/bge-small-en-v1.5-onnx-Q` |
| Reranker | off |
| Retrieval | hybrid (RRF k=60, keyword w=1, vector w=1, 100 candidates per retriever) |
| Query analysis | window w=0.15, top 3 +1, sub-query w=0 |
| Selection | limit=all stride=1 offset=0 types=all |
| Host | macos aarch64 · 8 CPU threads · embeddings on CPU |

## Evaluation suite `personal-starter`

20 synthetic personal conversations (facts, corrections, plans carried out or dropped, guesses, small talk).

20 conversations, 323 turns, replayed under policy `gov-3b434d14ac4d` in 3.3 s (suite hash `bbf3b126cfb5`). Percentages with 95% bootstrap intervals over conversations.

| | Precision | Recall | F1 | Scored |
|---|---|---|---|---|
| Storage | 95.7 [93.1–98.1] | 99.5 [98.4–100.0] | 97.6 [96.1–98.9] | 402 facts at checkpoints, 418 records |
| Retrieval | 96.1 [93.3–98.9] | 98.9 [97.3–100.0] | 97.5 [95.5–99.4] | 285 questions, top 5 |

| Rate | Value | Scored |
|---|---|---|
| Stale facts returned | 15.1 [6.3–25.9] | 16 of 106 questions about a corrected fact |
| Contamination | 0.0 [0.0–0.0] | 0 of 196 plans and guesses committed |

Storage precision: of the scored records committed and valid at a checkpoint, the part that are current facts. Storage recall: of the current facts, the part stored. Retrieval precision: the first hit is the current fact; recall: it is in the top 5.

