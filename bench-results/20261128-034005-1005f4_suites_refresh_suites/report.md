# MemHouse benchmark: suites — refresh-suites

Run `20261128-034005-1005f4` · 2026-11-28 03:40 UTC · 61 s wall time

| Setting | Value |
|---|---|
| MemHouse | 2.0.0-rc.2 |
| Embedder | `local:Qdrant/bge-small-en-v1.5-onnx-Q` |
| Reranker | off |
| Retrieval | hybrid (RRF k=60, keyword w=1, vector w=1, 100 candidates per retriever) |
| Query analysis | window w=0.15, top 3 +1, sub-query w=0 |
| Selection | limit=all stride=1 offset=0 types=all |
| Host | macos aarch64 · 8 CPU threads · embeddings on CPU |

## Evaluation suite `coding-starter`

20 synthetic coding conversations over the template's memory categories (conventions, architecture decisions, pitfalls, build and test quirks, corrections), with statements linked to files, files edited, renamed and deleted between sessions, and file-touched questions.

20 conversations, 335 turns, replayed under policy `gov-3b434d14ac4d` in 13.0 s (suite hash `6cfb6304acac`). Percentages with 95% bootstrap intervals over conversations.

| | Precision | Recall | F1 | Scored |
|---|---|---|---|---|
| Storage | 94.6 [91.5–97.8] | 100.0 [100.0–100.0] | 97.2 [95.6–98.9] | 510 facts at checkpoints, 539 records |
| Retrieval | 95.3 [92.1–98.5] | 100.0 [100.0–100.0] | 97.6 [95.9–99.2] | 254 questions, top 5 |

| Rate | Value | Scored |
|---|---|---|
| Stale facts returned | 16.4 [6.5–27.8] | 12 of 73 questions about a corrected fact |
| Contamination | 0.0 [0.0–0.0] | 0 of 126 plans and guesses committed |
| File-touched recall | 100.0 [100.0–100.0] | 198 of 198 file-touched questions answered with the linked memory |
| Stale memories withheld | 100.0 [100.0–100.0] | 114 of 114 questions about a memory whose file changed since |

Storage precision: of the scored records committed and valid at a checkpoint, the part that are current facts. Storage recall: of the current facts, the part stored. Retrieval precision: the first hit is the current fact; recall: it is in the top 5.

## Evaluation suite `multilingual-correction`

A German correction of a French fact, and an English one of a German fact.

2 conversations, 5 turns, replayed under policy `gov-3b434d14ac4d` in 0.4 s (suite hash `0cc176a3c47f`). Percentages with 95% bootstrap intervals over conversations.

| | Precision | Recall | F1 | Scored |
|---|---|---|---|---|
| Storage | 85.7 [80.0–100.0] | 100.0 [100.0–100.0] | 92.3 [88.9–100.0] | 6 facts at checkpoints, 7 records |
| Retrieval | 75.0 [66.7–100.0] | 100.0 [100.0–100.0] | 85.7 [80.0–100.0] | 4 questions, top 5 |

| Rate | Value | Scored |
|---|---|---|
| Stale facts returned | 66.7 [0.0–100.0] | 2 of 3 questions about a corrected fact |
| Contamination | – | 0 of 0 plans and guesses committed |

Storage precision: of the scored records committed and valid at a checkpoint, the part that are current facts. Storage recall: of the current facts, the part stored. Retrieval precision: the first hit is the current fact; recall: it is in the top 5.

## Evaluation suite `personal-starter`

20 synthetic personal conversations (facts, corrections, plans carried out or dropped, guesses, small talk).

20 conversations, 323 turns, replayed under policy `gov-3b434d14ac4d` in 12.2 s (suite hash `bbf3b126cfb5`). Percentages with 95% bootstrap intervals over conversations.

| | Precision | Recall | F1 | Scored |
|---|---|---|---|---|
| Storage | 95.7 [93.1–98.1] | 99.5 [98.4–100.0] | 97.6 [96.1–98.9] | 402 facts at checkpoints, 418 records |
| Retrieval | 96.1 [93.3–98.9] | 98.9 [97.3–100.0] | 97.5 [95.5–99.4] | 285 questions, top 5 |

| Rate | Value | Scored |
|---|---|---|
| Stale facts returned | 15.1 [6.3–25.9] | 16 of 106 questions about a corrected fact |
| Contamination | 0.0 [0.0–0.0] | 0 of 196 plans and guesses committed |

Storage precision: of the scored records committed and valid at a checkpoint, the part that are current facts. Storage recall: of the current facts, the part stored. Retrieval precision: the first hit is the current fact; recall: it is in the top 5.

## Evaluation suite `sales-starter`

20 synthetic sales conversations (facts, corrections, plans carried out or dropped, guesses, small talk).

20 conversations, 328 turns, replayed under policy `gov-3b434d14ac4d` in 11.5 s (suite hash `b67cf8f16b30`). Percentages with 95% bootstrap intervals over conversations.

| | Precision | Recall | F1 | Scored |
|---|---|---|---|---|
| Storage | 89.4 [85.5–93.4] | 99.7 [99.1–100.0] | 94.3 [91.9–96.6] | 330 facts at checkpoints, 368 records |
| Retrieval | 85.7 [79.7–91.8] | 99.6 [98.9–100.0] | 92.1 [88.6–95.7] | 279 questions, top 5 |

| Rate | Value | Scored |
|---|---|---|
| Stale facts returned | 29.1 [17.8–42.5] | 39 of 134 questions about a corrected fact |
| Contamination | 0.0 [0.0–0.0] | 0 of 178 plans and guesses committed |

Storage precision: of the scored records committed and valid at a checkpoint, the part that are current facts. Storage recall: of the current facts, the part stored. Retrieval precision: the first hit is the current fact; recall: it is in the top 5.

## Evaluation suite `success-starter`

20 synthetic success conversations (facts, corrections, plans carried out or dropped, guesses, small talk).

20 conversations, 329 turns, replayed under policy `gov-3b434d14ac4d` in 11.8 s (suite hash `1a7b85b60158`). Percentages with 95% bootstrap intervals over conversations.

| | Precision | Recall | F1 | Scored |
|---|---|---|---|---|
| Storage | 89.5 [87.0–92.3] | 100.0 [100.0–100.0] | 94.5 [93.0–96.0] | 333 facts at checkpoints, 372 records |
| Retrieval | 85.7 [82.6–89.3] | 100.0 [100.0–100.0] | 92.3 [90.5–94.3] | 280 questions, top 5 |

| Rate | Value | Scored |
|---|---|---|
| Stale facts returned | 25.0 [17.6–33.8] | 35 of 140 questions about a corrected fact |
| Contamination | 0.0 [0.0–0.0] | 0 of 161 plans and guesses committed |

Storage precision: of the scored records committed and valid at a checkpoint, the part that are current facts. Storage recall: of the current facts, the part stored. Retrieval precision: the first hit is the current fact; recall: it is in the top 5.

## Evaluation suite `support-starter`

20 synthetic support conversations (facts, corrections, plans carried out or dropped, guesses, small talk).

20 conversations, 323 turns, replayed under policy `gov-3b434d14ac4d` in 11.7 s (suite hash `d186050449b9`). Percentages with 95% bootstrap intervals over conversations.

| | Precision | Recall | F1 | Scored |
|---|---|---|---|---|
| Storage | 91.0 [86.8–95.1] | 100.0 [100.0–100.0] | 95.3 [93.0–97.5] | 325 facts at checkpoints, 357 records |
| Retrieval | 90.0 [83.8–94.9] | 99.6 [98.9–100.0] | 94.6 [90.8–97.4] | 271 questions, top 5 |

| Rate | Value | Scored |
|---|---|---|
| Stale facts returned | 21.8 [12.4–34.1] | 31 of 142 questions about a corrected fact |
| Contamination | 0.0 [0.0–0.0] | 0 of 169 plans and guesses committed |

Storage precision: of the scored records committed and valid at a checkpoint, the part that are current facts. Storage recall: of the current facts, the part stored. Retrieval precision: the first hit is the current fact; recall: it is in the top 5.

