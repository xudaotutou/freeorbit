# Harness comparison: FreeOrbit vs Pi vs OpenCode vs Command Code

Same six deterministic tasks, same model, same verifier, one host, three rounds per cell
(72 runs). Success is decided by each task's shell verifier, never by a model.

- **Model**: `deepseek/deepseek-v4-flash` on the Command Code Provider API
  (`https://api.commandcode.ai/provider/v1`, OpenAI-compatible), so every harness consumed
  the same model through the same endpoint.
- **Host**: AlmaLinux 9.9, 4 vCPU, 7.6 GB, no container for this run.
- **Versions**: FreeOrbit 0.7.0, OpenCode 2.5.1, Pi 1.9.0, Command Code CLI 1.96.1.
- **Invocations**: `orbitd run`, `opencode run --auto --format json`,
  `pi -p --mode json`, `cmd -p --yolo --output-format json`. All non-interactive, fresh
  workdir per run, no shared transcript or session state.

| harness | runs | success | turns | in tok/run | out tok/run | cache read/run | wall/run |
|---|---|---|---|---|---|---|---|
| pi | 18 | 100% | 3.6 | 2,382 | 314 | 3,769 | 27.0 s |
| FreeOrbit | 18 | 100% | 3.6 | 3,831 | 444 | 2,560 | 33.9 s |
| OpenCode | 18 | 100% | 3.9 | 5,226 | 318 | 15,957 | 32.5 s |
| Command Code | 18 | 100% | 4.6 | 75,643 | 567 | 57,515 | 36.9 s |

## What the numbers say

**The tasks are too easy for this model.** All four harnesses passed all 18 runs, so this is
a comparison of *efficiency*, not capability. Capability differences need harder tasks
(multi-file debugging, long-horizon work); these six are one-to-six model calls each.

**The harness's static prefix dominates input tokens.** Per model call, Command Code sends
about 15,800 input tokens (its tools, rules and skills), roughly ten times Pi's ~1,200. That
single number explains its 75.6k input tokens per run and its 57.5k cache reads. It is the
same shape Freehand reports in Table 1: Pi ~1.2K prefix, Codex ~15.1K. FreeOrbit and Pi are
in the same class; Command Code and Codex are in another.

**Caching changes the effective bill, not the ordering.** OpenCode and Command Code read
much more from the provider's prompt cache (15,957 and 57,515 tokens/run), because their
prefix is both large and stable. Counting only uncached input, Pi is still cheapest and
Command Code still the most expensive.

**Wall time is dominated by model latency, not by the harness.** The harness overhead
measured separately is ~42 ms per shell command (41 ms of which is `bash -lc` on this host)
and ~323 ms startup; against 3–5 s model calls that is noise. Rank order here (Pi fastest,
Command Code slowest) mostly reflects turn counts and how many tool round-trips each harness
makes, not process overhead.

**The 45-second build task separates polling policies.** Command Code took 10 turns and
166,784 input tokens on `long-wait`, the most of any harness; Pi took 5 turns and 2,361;
FreeOrbit 4 and 3,639; OpenCode 5 and 5,376. All four eventually succeeded, unlike the
fixed-30 s arm in the earlier benchmark — these harnesses all let the model wait or poll in
the background.

## Caveats

- One host, one model, three rounds. Wall times are not normalized across hardware or API
  latency the way Freehand normalizes its runtimes.
- Token figures are each harness's own accounting of the same provider responses; the model
  and price are shared, so they are comparable, but a harness that counts reasoning tokens
  differently will shift slightly.
- Provider-side prompt caching persists across runs, so cache-read counts reflect a warm
  cache, not just the harness.
- These are small tasks. Treat the table as "what each harness costs to do trivial work",
  not as a capability ranking.

## Reproduce

```bash
export CMD_API_KEY=...                      # Command Code Provider API key
BENCH_BIN=./host/target/release/orbitd BENCH_COMPONENT=./dist/orbit-agent.component.wasm \
  sh bench/compare.sh > bench/compare-results.jsonl
python3 bench/compare_report.py bench/compare-results.jsonl > bench/COMPARE.md
```

Raw rows: [compare-results.jsonl](compare-results.jsonl).
