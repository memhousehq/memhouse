#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
"""Compare two benchmark runs question by question, from a CSV of their metrics.

The CSV has a `question_id` column and, for each metric, one column per run: `<run>_<metric>`, with
the two run names given first. Prints for each metric the two means, the mean difference with its
95% range, and how many questions got better and worse, in points (0 to 100). The range is the
percentile bootstrap of the paired differences, with a fixed seed, so it prints the same every time.

    scripts/paired_ranges.py small base < bench-results/<run>/paired.csv
"""
import csv
import random
import sys

RESAMPLES = 10_000


def main() -> int:
    if len(sys.argv) != 3:
        print(__doc__, file=sys.stderr)
        return 2
    first, second = sys.argv[1:]
    rows = list(csv.DictReader(sys.stdin))
    metrics = [c.removeprefix(f"{first}_") for c in rows[0] if c.startswith(f"{first}_")] if rows else []
    if not metrics:
        print(f"no rows, or no column that starts with {first}_", file=sys.stderr)
        return 1
    print(f"{len(rows)} questions, {RESAMPLES} resamples")
    print(f"| Metric | {first} | {second} | Difference [95% range] | Better / worse |\n|---|---|---|---|---|")
    for metric in metrics:
        a = [100 * float(r[f"{first}_{metric}"]) for r in rows]
        b = [100 * float(r[f"{second}_{metric}"]) for r in rows]
        diff = [y - x for x, y in zip(a, b)]
        n = len(diff)
        rng = random.Random(0)
        means = sorted(sum(rng.choices(diff, k=n)) / n for _ in range(RESAMPLES))
        low, high = means[int(0.025 * RESAMPLES)], means[int(0.975 * RESAMPLES) - 1]
        better, worse = sum(d > 1e-9 for d in diff), sum(d < -1e-9 for d in diff)
        print(f"| {metric} | {sum(a) / n:.1f} | {sum(b) / n:.1f} | {sum(diff) / n:+.1f} [{low:.1f} to {high:.1f}] | {better} / {worse} |")
    return 0


if __name__ == "__main__":
    sys.exit(main())
