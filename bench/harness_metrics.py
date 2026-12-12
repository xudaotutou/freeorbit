#!/usr/bin/env python3
"""Extract comparable metrics from one harness run's output.

Each harness reports usage its own way; this normalises them to
{turns, in_tokens, out_tokens, cache_read}. Turns counts model calls.
"""
import json
import pathlib
import sys

harness, workdir = sys.argv[1], pathlib.Path(sys.argv[2])


def parse_lines(name):
    p = workdir / name
    if not p.exists():
        return []
    out = []
    for line in p.read_text(errors="replace").splitlines():
        line = line.strip()
        if not line.startswith("{"):
            continue
        try:
            out.append(json.loads(line))
        except json.JSONDecodeError:
            continue
    return out


def limes():
    # A workdir from the v0.7.0 comparison, before the FreeOrbit -> Limes rename, holds its
    # session under .orbit; read that too so old workdirs still report metrics.
    for state in (".limes", ".orbit"):
        meta = workdir / state / "sessions/bench/meta.json"
        if meta.exists():
            break
    else:
        return {}
    m = json.loads(meta.read_text())
    return {
        "turns": m.get("turns", 0),
        "in_tokens": m.get("in_tokens", 0),
        "out_tokens": m.get("out_tokens", 0),
        "cache_read": m.get("cached_tokens", 0),
    }


def cmd():
    events = parse_lines("out.jsonl")
    turns = 0
    usage = {}
    for e in events:
        ev = e.get("event") or e
        if ev.get("type") == "turn_end":
            turns += 1
        if ev.get("type") == "run_end":
            usage = (ev.get("result") or {}).get("usage") or usage
        if e.get("subtype") == "success" and e.get("usage"):
            usage = e["usage"]
    return {
        "turns": turns,
        "in_tokens": usage.get("inputTokens", 0),
        "out_tokens": usage.get("outputTokens", 0),
        "cache_read": usage.get("cacheReadTokens", 0),
    }


def pi():
    events = parse_lines("out.jsonl")
    turns = 0
    tin = tout = tcache = 0
    for e in events:
        if e.get("type") != "turn_end":
            continue
        turns += 1
        u = (e.get("message") or {}).get("usage") or {}
        tin += u.get("input", 0)
        tout += u.get("output", 0)
        tcache += u.get("cacheRead", 0)
    return {"turns": turns, "in_tokens": tin, "out_tokens": tout, "cache_read": tcache}


def opencode():
    events = parse_lines("out.jsonl")
    turns = 0
    tin = tout = tcache = 0
    for e in events:
        if e.get("type") != "step_finish":
            continue
        turns += 1
        t = (e.get("part") or {}).get("tokens") or {}
        tin += t.get("input", 0)
        tout += t.get("output", 0)
        tcache += (t.get("cache") or {}).get("read", 0)
    return {"turns": turns, "in_tokens": tin, "out_tokens": tout, "cache_read": tcache}


HARNESSES = {
    "limes": limes,
    # Rows and cached workdirs from before the rename still name this harness `freeorbit`.
    "freeorbit": limes,
    "opencode": opencode,
    "pi": pi,
    "cmd": cmd,
}

if __name__ == "__main__":
    print(json.dumps(HARNESSES[harness]()))
