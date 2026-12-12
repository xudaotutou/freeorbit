#!/usr/bin/env python3
"""Aggregate benchmark JSONL into a Freehand-style report.

    python3 bench/report.py bench/results.jsonl > bench/REPORT.md

Rows recorded before the FreeOrbit -> Limes rename (the archived REPORT.md is one) carry no
harness label and keep their old summaries verbatim; only the heading names the current
project, so an old results.jsonl still regenerates.

Cost is recomputed from tokens at the model's *list* price (BENCH_PRICE_IN /
BENCH_PRICE_OUT per 1M tokens), because a free tier reports $0 and that would hide the
difference the benchmark exists to measure.
"""
import json
import os
import statistics as st
import sys

PRICE_IN = float(os.environ.get("BENCH_PRICE_IN", "0.01"))
PRICE_OUT = float(os.environ.get("BENCH_PRICE_OUT", "0.04"))


def cost(row):
    return (row["in_tokens"] * PRICE_IN + row["out_tokens"] * PRICE_OUT) / 1_000_000


def mean(values):
    return st.mean(values) if values else 0.0


def main(path):
    header = ""
    rows = []
    with open(path) as f:
        for line in f:
            line = line.strip()
            if not line:
                continue
            if line.startswith("#"):
                header = line
                continue
            rows.append(json.loads(line))
    if not rows:
        print("no rows")
        return

    excluded = [r for r in rows if "rate-limit" in (r.get("summary") or "")]
    rows = [r for r in rows if "rate-limit" not in (r.get("summary") or "")]

    configs = []
    for r in rows:
        if r["config"] not in configs:
            configs.append(r["config"])
    tasks = []
    for r in rows:
        if r["task"] not in tasks:
            tasks.append(r["task"])

    print("# Limes benchmark")
    print()
    if header:
        print(header.lstrip("# ").strip())
        print()
    if excluded:
        print(f"{len(excluded)} run(s) excluded: the free tier answered 429 and the run never "
              "reached the task (environment, not harness).")
        print()
    print(f"Cost uses list prices ${PRICE_IN:.2f}/${PRICE_OUT:.2f} per 1M tokens "
          "(a free tier reports $0, which would hide the comparison).")
    print()

    # ---- headline per configuration -------------------------------------------------
    print("## Harness configuration")
    print()
    print("| config | runs | success | turns | in tok | out tok | cost/task | cost/solved | wall/task |")
    print("|---|---|---|---|---|---|---|---|---|")
    for c in configs:
        sub = [r for r in rows if r["config"] == c]
        solved = sum(r["ok"] for r in sub)
        total_cost = sum(cost(r) for r in sub)
        print("| {} | {} | {:.0f}% | {:.1f} | {:.0f} | {:.0f} | ${:.6f} | ${:.6f} | {:.1f}s |".format(
            c, len(sub), 100 * solved / len(sub),
            mean([r["turns"] for r in sub]),
            mean([r["in_tokens"] for r in sub]),
            mean([r["out_tokens"] for r in sub]),
            total_cost / len(sub),
            (total_cost / solved) if solved else float("inf"),
            mean([r["wall_ms"] for r in sub]) / 1000,
        ))
    print()

    interrupted = [r for r in rows if r.get("status") == "interrupted"]
    if interrupted:
        print(f"Note: {len(interrupted)} run(s) ended `interrupted` because the model issued a "
              "broad `pkill -f` whose pattern matched the host's own argv (the task text is in "
              "it). Task success is still decided by the verifier.")
        print()

    # ---- per task -------------------------------------------------------------------
    print("## Per task")
    print()
    head = "| task | " + " | ".join(f"{c}: ok / turns / tok / s" for c in configs) + " |"
    print(head)
    print("|---" * (len(configs) + 1) + "|")
    for t in tasks:
        cells = []
        for c in configs:
            sub = [r for r in rows if r["config"] == c and r["task"] == t]
            if not sub:
                cells.append("-")
                continue
            cells.append("{}/{} {:.0f} {:.0f} {:.0f}s".format(
                sum(r["ok"] for r in sub), len(sub),
                mean([r["turns"] for r in sub]),
                mean([r["in_tokens"] + r["out_tokens"] for r in sub]),
                mean([r["wall_ms"] for r in sub]) / 1000,
            ))
        print(f"| {t} | " + " | ".join(cells) + " |")
    print()

    # ---- the polling tax ------------------------------------------------------------
    if "long-wait" in tasks:
        print("## The polling tax (long-wait)")
        print()
        print("A 45 s build. The default arm lets the model wait in one call; the fixed30 arm "
              "caps every command at 30 s and asks it to poll.")
        print()
        print("| config | ok | turns | in tok | out tok | cost | wall |")
        print("|---|---|---|---|---|---|---|")
        for c in configs:
            sub = [r for r in rows if r["config"] == c and r["task"] == "long-wait"]
            if not sub:
                continue
            print("| {} | {}/{} | {:.1f} | {:.0f} | {:.0f} | ${:.4f} | {:.1f}s |".format(
                c, sum(r["ok"] for r in sub), len(sub),
                mean([r["turns"] for r in sub]),
                mean([r["in_tokens"] for r in sub]),
                mean([r["out_tokens"] for r in sub]),
                mean([cost(r) for r in sub]),
                mean([r["wall_ms"] for r in sub]) / 1000,
            ))
        print()


if __name__ == "__main__":
    main(sys.argv[1] if len(sys.argv) > 1 else "bench/results.jsonl")
