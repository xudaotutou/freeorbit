#!/usr/bin/env python3
"""Aggregate a cross-harness comparison JSONL into one table.

    python3 bench/compare_report.py bench/compare-results.jsonl > bench/COMPARE.md
"""
import json
import statistics as st
import sys

# The v0.7.0 comparison was run before the FreeOrbit -> Limes rename and its raw rows still
# carry the old harness name; group and display them under the current one so an archived
# compare-results.jsonl regenerates a table that matches today's scripts.
ALIASES = {"freeorbit": "limes"}


def canonical(harness):
    return ALIASES.get(harness, harness)


def mean(xs):
    return st.mean(xs) if xs else 0.0


def main(path):
    rows, header, aliased = [], "", False
    for line in open(path):
        line = line.strip()
        if not line:
            continue
        if line.startswith("#"):
            header = line
            continue
        raw = json.loads(line)
        r = dict(raw)
        r["harness"] = canonical(raw["harness"])
        aliased = aliased or r["harness"] != raw["harness"]
        rows.append(r)
    if not rows:
        print("no rows")
        return

    harnesses, tasks = [], []
    for r in rows:
        if r["harness"] not in harnesses:
            harnesses.append(r["harness"])
        if r["task"] not in tasks:
            tasks.append(r["task"])

    # a run whose harness crashed before the model answered has no turns; keep it, it is a
    # real harness failure, but do not divide by zero below.
    print("# Harness comparison")
    print()
    if header:
        print(header.lstrip("# ").strip())
        print()
    print("Same tasks, same model, same verifier. `turns` = model calls; tokens come from each")
    print("harness's own accounting (opencode and cmd report provider usage, pi reports its")
    print("per-turn usage, limes reports what the host charged). Wall time is the whole run.")
    if aliased:
        print()
        print("Rows recorded as `freeorbit` predate the rename: they are the Limes harness at")
        print("v0.7.0 and are counted under `limes` above.")
    print()

    print("| harness | runs | success | turns | in tok/run | out tok/run | cache read/run | wall mean | wall median |")
    print("|---|---|---|---|---|---|---|---|---|")
    for h in harnesses:
        sub = [r for r in rows if r["harness"] == h]
        solved = sum(r["ok"] for r in sub)
        walls = [r["wall_ms"] / 1000 for r in sub]
        print("| {} | {} | {:.0f}% | {:.1f} | {:.0f} | {:.0f} | {:.0f} | {:.1f}s | {:.1f}s |".format(
            h, len(sub), 100 * solved / len(sub),
            mean([r["turns"] for r in sub]),
            mean([r["in_tokens"] for r in sub]),
            mean([r["out_tokens"] for r in sub]),
            mean([r["cache_read"] for r in sub]),
            mean(walls), st.median(walls),
        ))
    print()

    print("## Per task (ok / turns / input tokens)")
    print()
    print("| task | " + " | ".join(harnesses) + " |")
    print("|---" * (len(harnesses) + 1) + "|")
    for t in tasks:
        cells = []
        for h in harnesses:
            sub = [r for r in rows if r["harness"] == h and r["task"] == t]
            if not sub:
                cells.append("-")
            else:
                cells.append("{}/{} {:.0f} {:.0f}".format(
                    sum(r["ok"] for r in sub), len(sub),
                    mean([r["turns"] for r in sub]),
                    mean([r["in_tokens"] for r in sub]),
                ))
        print(f"| {t} | " + " | ".join(cells) + " |")
    print()

    failed = [r for r in rows if r["exit"] != 0]
    if failed:
        print(f"{len(failed)} run(s) exited non-zero (timeout, harness error, or a model refusal):")
        for r in failed[:10]:
            print(f"  {r['harness']}/{r['task']} r{r['round']} exit={r['exit']} turns={r['turns']}")
        print()


if __name__ == "__main__":
    main(sys.argv[1] if len(sys.argv) > 1 else "bench/compare-results.jsonl")
