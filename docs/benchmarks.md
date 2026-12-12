# Benchmarks

Freehand's evaluation is five benchmarks on frontier models; we cannot reproduce that model
side. We can reproduce its measurement shape and the claim that matters most for a harness
of this design — **who sets the command timeout, and what polling costs**. `bench/` runs six
deterministic tasks whose success a shell verifier decides (no LLM judge), on one machine,
against one model, in two arms:

- **default** — the runtime as shipped: the model chooses each command's timeout.
- **fixed30** — `ORBIT_MAX_COMMAND_TIMEOUT=30` plus an instruction to poll: the enforced
  fixed cutoff Freehand's Figure 7c is about.

Model: `upstage/solar-mini-4-5:free` (the only free model on the endpoint), 3 rounds per
cell, priced at its list $0.01/$0.04 per 1M tokens. Host: AlmaLinux 9.9, 4 vCPU.

| arm | valid runs | success | turns | in tok | out tok | cost/task | wall/task |
|---|---|---|---|---|---|---|---|
| default | 16 | 94% | 3.3 | 3,648 | 195 | $0.000044 | 20.7 s |
| fixed30 | 15 | 73% | 7.0 | 16,162 | 4,707 | $0.000350 | 85.9 s |

**The polling tax**, on a task whose build takes 45 s and whose final artifact must exist:

| arm | ok | turns | in tok | out tok | wall |
|---|---|---|---|---|---|
| default | 3/3 | 3.7 | 3,519 | 131 | 55 s |
| fixed30 | 0/3 | 24.3 | 69,724 | 22,911 | 396 s |

Under a hard 30 s cutoff the build is killed before it can finish, so the model polls and
retries: **20× the input tokens, 175× the output tokens, 7× the wall time, and it never
succeeds.** This is the same effect Freehand measured as 334 polling calls at over 10× the
cost; the mechanism is the fixed cutoff, not the model.

Runtime overhead, same host, scripted model (so it measures the runtime): 323 ms from
process start to the first model call, 42 ms per command — of which 41 ms is `bash -lc`
itself on this host, so the runtime's own share is about 1 ms — 30.9 MB resident per
session, 28.2 MB image (2.7 MB of it is the gateway binary), 1.15 s container start.

**Cross-harness comparison.** The same six tasks, the same model
(`deepseek/deepseek-v4.1-flash`, the cheapest model on the catalog) and the same verifiers,
run through four harnesses, three rounds each, interleaved so API-latency drift cannot be
attributed to whichever ran first. All four passed all 18 runs — these tasks are too easy
for this model, so the table measures efficiency, not capability:

| harness | success | turns | in tok/run | cache read/run | wall median |
|---|---|---|---|---|---|
| FreeOrbit | 100% | 3.7 | 3,735 | 1,515 | 8.6 s |
| Pi | 100% | 3.6 | 3,572 | 2,503 | 7.9 s |
| OpenCode | 100% | 3.6 | 11,421 | 7,026 | 9.5 s |
| Command Code | 100% | 4.0 | 64,364 | 52,800 | 17.1 s |

The striking number is the static prefix each harness pays on every call: Command Code sends
about 15.8K input tokens per model call, four times Pi's 1.2K — the same shape Freehand
reports for Codex (~15.1K) versus Pi (~1.2K). FreeOrbit sits with Pi. Our first pass ran the
harnesses sequentially and made FreeOrbit look 3× slower; that was an API-latency window, not
the harness, and the interleaved rerun is why this table is worth trusting. Method, versions
and caveats: [bench/COMPARE.md](../bench/COMPARE.md).

**Caveats, stated rather than implied:** the model is a free mini model, so absolute success
rates say nothing about frontier capability — only the within-model arm comparison is
meaningful. 5 of 36 runs are excluded because the free tier answered 429 before the task
started. One run ended `interrupted` because the model issued a broad `pkill -f` whose
pattern matched the host's own argv (the task text is in it); the verifier still decides
success.

```bash
export ORBIT_API_KEY=... ORBIT_MODEL=... ORBIT_API_BASE=...
sh bench/selftest.sh                       # prove the verifiers are not lying
BENCH_BIN=./host/target/release/orbitd BENCH_COMPONENT=./dist/orbit-agent.component.wasm \
BENCH_ROUNDS=3 bench/run-all.sh > bench/results.jsonl
python3 bench/report.py bench/results.jsonl > bench/REPORT.md
```

The raw rows are in [bench/results.jsonl](../bench/results.jsonl) and the generated report in
[bench/REPORT.md](../bench/REPORT.md); overhead numbers in [bench/overhead.txt](../bench/overhead.txt).

## Harness arms: the experiment this feature exists for

Everything above measures the **minimal** loop. The harness set ([ADR
0008](adr/0008-harness-selection.md)) exists to test a different claim: a model that chooses
how a subtask is approached beats a loop fixed before the task.

```
minimal  the run's own loop, no delegation
plan     the planning policy as the root loop, no delegation
chosen   minimal root, sub-agents on, plan offered; one line tells the model it may delegate
```

`bench/harness-arms.sh` runs the three arms over the same tasks and model; its rows carry the
session's `harness`, its `component_sha256`, how many subtasks the model delegated and to
which loops. `bench/arms_report.py` turns that into a table.

```bash
ORBIT_API_KEY=... ORBIT_MODEL=... bench/harness-arms.sh > bench/arms.jsonl
python3 bench/arms_report.py bench/arms.jsonl > bench/ARMS.md
```

**Status: designed, not measured.** The three arms and the runner exist; running them needs a
frontier model, and no number is published here until one is. The honest expectation from
Freehand's ablation is that the fixed-plan arm costs more at equal accuracy on short tasks,
and that the interesting question is *when* the chosen arm delegates — `delegated` and
`child loops` are the columns to read first.

### Running it yourself

The arms need one thing this repository cannot provide: a model. Any OpenAI-compatible
endpoint works, because the runtime speaks Chat Completions; with a GPT key nothing has to be
pointed anywhere (the default base is `https://api.openai.com/v1`).

```bash
make host kernel                     # once; builds orbitd and both components

export ORBIT_API_KEY=sk-...          # the provider key, for this shell only
export ORBIT_MODEL=gpt-4.1-mini      # a model your account can call
# Optional but wanted: list prices per 1M tokens, so the cost column is the model's, not a default.
export ORBIT_PRICE_IN=0.40 ORBIT_PRICE_OUT=1.60
orbitd models                        # check the endpoint answers and what context it reports

bench/harness-arms.sh > bench/arms.jsonl
python3 bench/arms_report.py bench/arms.jsonl > bench/ARMS.md
```

Read the report's last two columns first: `delegated` and `child loops`. On the `chosen` arm
they say whether the model took the option at all; if it is 0 on every task, the tasks were
too small to split and the arm measures nothing. Try `BENCH_TASKS=multi-file parse-log` for
tasks that decompose. `BENCH_ROUNDS=3` is the default; three arms × six tasks × three rounds
is 54 runs, so start with one task and one round to check the plumbing and the bill.
