#!/usr/bin/env python3
"""Summarise `bench/harness-arms.sh` output: what each arm scored, spent, and delegated.

    bench/harness-arms.sh > bench/arms.jsonl
    python3 bench/arms_report.py bench/arms.jsonl > bench/ARMS.md

Per arm: runs, success, mean turns / tokens / cost (reported by the gateway-less meta) and
wall time, plus how many subtasks the model delegated and to which loops. The last column is
the one this experiment exists for: a fixed arm delegates nothing by construction, the chosen
arm shows whether the model used the option and how much it cost.
"""

import json
import sys
from collections import Counter, defaultdict


def main(path: str) -> int:
    rows = []
    with open(path, encoding="utf-8") as handle:
        for line in handle:
            line = line.strip()
            if not line or line.startswith("#"):
                continue
            try:
                rows.append(json.loads(line))
            except json.JSONDecodeError:
                continue
    if not rows:
        print("no rows: run bench/harness-arms.sh first", file=sys.stderr)
        return 2

    arms = defaultdict(list)
    for row in rows:
        arms[row.get("config", "?")].append(row)

    print("| arm | runs | success | turns | in tok | out tok | cost/task | wall/task | delegated | child loops |")
    print("|---|---|---|---|---|---|---|---|---|---|")
    for arm, group in arms.items():
        runs = len(group)
        success = sum(1 for r in group if r.get("ok")) / runs
        turns = sum(r.get("turns", 0) for r in group) / runs
        in_tok = sum(r.get("in_tokens", 0) for r in group) / runs
        out_tok = sum(r.get("out_tokens", 0) for r in group) / runs
        cost = sum(r.get("cost_usd_reported", 0.0) for r in group) / runs
        wall = sum(r.get("wall_ms", 0) for r in group) / runs / 1000.0
        delegated = sum(r.get("delegated", 0) for r in group)
        loops = Counter()
        for row in group:
            for part in str(row.get("child_harnesses", "")).split(";"):
                part = part.strip()
                if not part:
                    continue
                count, _, name = part.partition(" ")
                loops[name] += int(count)
        child = ", ".join(f"{n}×{c}" for n, c in sorted(loops.items())) or "—"
        print(
            f"| {arm} | {runs} | {success:.0%} | {turns:.1f} | {in_tok:,.0f} | "
            f"{out_tok:,.0f} | ${cost:.6f} | {wall:.1f} s | {delegated} | {child} |"
        )
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1] if len(sys.argv) > 1 else "bench/arms.jsonl"))
