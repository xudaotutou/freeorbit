# Harness comparison: FreeOrbit vs Pi vs OpenCode vs Command Code

Same six deterministic tasks, same model, same verifier, one host, three rounds per cell
(72 runs). Success is decided by each task's shell verifier, never by a model.

- **Model**: `deepseek/deepseek-v4.1-flash` — the current default and the cheapest of the
  Command Code catalog — served by the Command Code Provider API
  (`https://api.commandcode.ai/provider/v1`, OpenAI-compatible), so every harness consumed
  the same model through the same endpoint.
- **Host**: AlmaLinux 9.9, 4 vCPU, 7.6 GB, no container for this run.
- **Versions**: FreeOrbit 0.7.0, OpenCode 2.5.1, Pi 1.9.0, Command Code CLI 1.96.1.
- **Invocations**: `orbitd run`, `opencode run --auto --format json`,
  `pi -p --mode json`, `cmd -p --yolo --output-format json`. All non-interactive, fresh
  workdir per run, no shared session state.
- **Order**: harnesses are interleaved within each (task, round) and the order rotates, so a
  slow window of API latency is spread across all four instead of falling on whichever ran
  first. Each row records its start time.

| harness | runs | success | turns | in tok/run | out tok/run | cache read/run | wall mean | wall median |
|---|---|---|---|---|---|---|---|---|
| FreeOrbit | 18 | 100% | 3.7 | 3,735 | 375 | 1,515 | 15.0 s | **8.6 s** |
| Pi | 18 | 100% | 3.6 | 3,572 | 305 | 2,503 | 15.3 s | 7.9 s |
| OpenCode | 18 | 100% | 3.6 | 11,421 | 296 | 7,026 | 17.5 s | 9.5 s |
| Command Code | 18 | 100% | 4.0 | 64,364 | 466 | 52,800 | 27.2 s | 17.1 s |

## What the numbers say

**These tasks are too easy for this model.** All four harnesses passed all 18 runs again, so
this measures *efficiency*, not capability. Capability differences need harder tasks
(multi-file debugging, long-horizon work); these six are one-to-seven model calls each.

**The harness's static prefix dominates input tokens.** Command Code sends roughly 15,800
input tokens per model call (tools, rules, skills), about four times Pi's ~1,200 and the same
shape Freehand reports for Codex (~15.1K) versus Pi (~1.2K). At four turns that is 64k tokens
per run, 17× FreeOrbit and Pi. OpenCode lands higher than in the previous model run because
its prompt includes more per-call context; its cache reads (7,026/run) offset part of it.

**FreeOrbit is in the same efficiency class as the purpose-built minimal harness.** Median
run time 8.6 s against Pi's 7.9 s, turns within 0.1, input tokens within 5%. Its small extra
cost is the transcript protocol (one JSON action per turn) rather than a large prefix.

**Wall time is dominated by the provider, not the harness.** The runtime's own overhead,
measured separately with a scripted model, is ~323 ms startup and ~42 ms per shell command
(41 ms of which is `bash -lc` on this host). With 3–4 model calls at ~1–2 s each, the
harness's own share is a small fraction of the wall number.

## A methodology note worth keeping

The first pass ran harnesses sequentially (FreeOrbit for all tasks, then OpenCode, then Pi,
then Command Code). It reported FreeOrbit at 35.9 s mean / 24.6 s median and Pi at 16.6 s /
8.3 s — a gap that looked like a harness problem. It was not: a direct re-measurement of the
same request later returned in 1.4 s, and the per-turn footers showed ~16 s per call during
that window. Interleaving the harnesses and rotating the order collapsed the gap
(15.0 s mean / 8.6 s median vs Pi's 15.3 / 7.9). **Time-varying API latency will be
misattributed to whichever harness ran first; interleave, or don't report wall time.**

## Caveats

- One host, one model, three rounds. Wall times are not normalized across hardware or API
  latency the way Freehand normalizes its runtimes; that is exactly why the ordering matters.
- Token figures are each harness's own accounting of the same provider responses. The model
  and price are shared, so they are comparable; a harness counting reasoning tokens
  differently will shift slightly.
- Provider-side prompt caching persists across runs, so cache-read counts reflect a warm
  cache, not only the harness.
- These are small tasks. Treat the table as "what each harness costs to do trivial work", not
  as a capability ranking.

## Reproduce

```bash
export CMD_API_KEY=...                      # Command Code Provider API key
MODEL=deepseek/deepseek-v4.1-flash \
BENCH_BIN=./host/target/release/orbitd BENCH_COMPONENT=./dist/orbit-agent.component.wasm \
  sh bench/compare.sh > bench/compare-results.jsonl
python3 bench/compare_report.py bench/compare-results.jsonl > bench/COMPARE.md
```

Raw rows (with per-run start times): [compare-results.jsonl](compare-results.jsonl).
