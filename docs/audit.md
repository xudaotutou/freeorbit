# The usage ledger: a hash chain, and what it proves

Status: implemented — gateway hash chain, `audit/` verifier, `tests/audit_tests.sh`
Date: 2026-12-11
Related: [ADR 0005](adr/0005-security-posture.md), [ADR 0006](adr/0006-console-control-plane.md),
[operations](operations.md), [limitations](limitations.md)

## Why this file is evidence and a transcript is not

The gateway (`gateway/gateway.mbtx`) is the only process that sees every model response, and
it runs outside the sandbox: the model's commands cannot reach it or the file it writes. The
ledger therefore records what was actually spent, in a place the thing being recorded cannot
edit. ADR 0006 put it plainly: the transcript is the model's working memory, **not evidence** —
the model is invited to rewrite it. Evidence is the gateway ledger plus the console's launch
records.

"Outside the sandbox" is not the same as "tamper-evident", though. An operator with a text
editor, a restored backup, a truncated volume or a second process can still change the file
after the fact. The hash chain is what makes such a change visible without trusting the
gateway to admit it: every line commits to the one before it, so the file can be checked by
someone who was not there when it was written.

## The line format

One forwarded model call is one JSON line, appended with `O_APPEND`. A real one:

```json
{"ts":1796971265,"model":"model-a","input_tokens":120,"output_tokens":30,"cached_tokens":7,"cost_usd":null,"status":200,"duration_ms":2,"prev":"0000000000000000000000000000000000000000000000000000000000000000","hash":"50103c2fbbda5bbc18814b2e026433641c2c98aaf8fd62e4ffac2fc66b850a30"}
```

- The field order is part of the format: `ts`, `model`, `input_tokens`, `output_tokens`,
  `cached_tokens`, `cost_usd`, `status`, `duration_ms`, an optional `error`, then `prev`, then
  `hash`. A line with the same values in another order is a different line.
- `prev` is the previous line's `hash`; on the first line it is 64 zeros (the *genesis* hash
  constant).
- `hash` is the SHA-256 of the line's JSON text with the `,"hash":"…"` suffix removed. That
  text ends with the `prev` field, so the previous hash is inside the preimage — not besides
  it. Concretely, for a line `L`:

  ```text
  hash = SHA-256( L with ,"hash":"<hash>" removed )        (bytes are UTF-8, no BOM)
  ```

  The verifier does not re-serialise the JSON: it hashes the raw bytes it read. Reordered
  keys, added whitespace or a reformatted number are therefore breaks, not silent
  renormalisations.
- `cost_usd` is `null` when the provider did not price the call. The summary counts those
  separately instead of folding them into `$0`.
- The chain head is process state in the gateway and is re-read from the last line at startup,
  so a restart continues the chain instead of starting a second one.

Because the hash is over bytes, the writer and the verifier are deliberately separate
implementations: MoonBit in `gateway/gateway.mbtx`, Rust in `audit/`. A bug in either shows up
as a broken chain instead of as two programs agreeing on the same mistake.

## What the chain proves

Given a ledger file and its genesis:

1. **The lines are the ones that were written, in the order they were written.** Changing any
   byte of any line, deleting a line, inserting one, or swapping two lines breaks the link at
   the first affected line. `orbitd-audit verify` names that line and prints the expected and
   actual hash.
2. **The file as a whole was appended to, not rewritten from the middle.** A chain cannot be
   edited in place and remain valid: to change line *k* you must recompute every hash from
   *k* to the end.
3. **A break is localised.** The first break is reported; nothing after it is claimed to be
   verifiable, because the only thing that could re-anchor it is the hash that just failed.

## What the chain does not prove

The chain is a powerful property and a narrow one. It does **not** prove:

- **Completeness.** A gateway that never logs a call produces a perfectly valid chain. The
  chain proves the ledger was not edited afterwards; it says nothing about whether every call
  reached the ledger, whether the gateway crashed between the provider's response and the
  append, or whether the deployment's `ORBIT_AUDIT_FILE` ever pointed here.
- **Attribution.** A line says "a call with this model and this usage happened"; it does not
  say which session, user, or task caused it, beyond what the model name and timestamp carry.
- **The writer's honesty.** The gateway holds the chain-writing code. A modified or malicious
  gateway can write a valid chain of false lines. The chain defends the *file's history*, not
  the *process that wrote it* — that is the same trust boundary as ADR 0005's "the gateway
  holds the credential".
- **That the tail was not truncated.** Removing the last line(s) leaves a shorter but
  internally valid chain. The chain has no notion of "how long the file should be". `seal`
  exists for exactly this.
- **That line framing was not changed.** The hash covers line contents, not the newline
  between them or trailing bytes after the last line. Again: `seal`.

## The seal

`orbitd-audit seal <usage.jsonl> --key-file <key>` writes `<usage.jsonl>.seal`:

```json
{
  "version": 1,
  "algorithm": "hmac-sha256",
  "bytes": 570,
  "lines": 4,
  "last_hash": "9d8ebf9bdced1e73afff2a485460440ae354b0f4099322cc628fe0a7740988b1",
  "hmac": "26185d08cc5b26b7171dff0353e571f8810ca2f6aa3f1f2b4f9f16efa5fe717e",
  "created_at": 1796971760
}
```

- `hmac` is HMAC-SHA256 over the file's **exact bytes** under the operator's key. `bytes`,
  `lines` and `last_hash` are checked first, so truncation, an appended newline, or a
  re-chained rewrite are all reported as a seal mismatch.
- **The key never goes near the gateway.** It is the auditor's/operator's key; the gateway
  only writes the chain. Anyone who holds the ledger without the key can check the chain but
  cannot check (or forge) the seal.
- `created_at` is informational. It is not covered by the HMAC and is not evidence of when
  anything happened.
- The seal does **not** protect the key, and a leaked key makes every seal forgeable. Key
  custody is the operator's problem; the format does not pretend otherwise.
- The gateway refuses nothing about keys because it has none. `orbitd-audit verify --seal`
  requires `--key-file`; a seal checked without its key would be theatre.
- Sealing is refused on a ledger whose chain does not verify: a seal over a known-broken file
  would bless the break.

A seal file is not secret. Publishing it is fine; publishing the key is not.

## Commands

```
orbitd-audit verify <usage.jsonl> [--json] [--seal <file.seal> --key-file <key>]
orbitd-audit hashchain check <usage.jsonl> [--json]     # chain only, no seal options
orbitd-audit summary <usage.jsonl> [--json]
orbitd-audit export <usage.jsonl> --format jsonl|csv [--since <unix-seconds>] [--until <unix-seconds>] [--model <name>]
orbitd-audit seal <usage.jsonl> --key-file <key> [--out <file.seal>]
```

Exit codes are the scripting interface:

| code | meaning |
|---|---|
| 0 | the check passed |
| 1 | the ledger is broken: hash mismatch, broken link, malformed line, seal mismatch |
| 2 | usage or I/O error: bad arguments, unreadable ledger/seal/key, a seal without its key — nothing was decided about the ledger |

`verify` prints the first break with the line number and both hashes:

```
usage ledger: /audit/usage.jsonl
lines: 4
chain: BROKEN at line 2
  hash mismatch: the line's bytes were changed
  expected hash: d063ebf0e7da7866ab731201af328ab951d32461ac67875b3f3d65862c28cedb
  actual hash:   9d8ebf9bdced1e73afff2a485460440ae354b0f4099322cc628fe0a7740988b1
```

`--json` gives the same facts as an object (`ok`, `lines`, `chain.broken.kind` = `hash-mismatch`,
`prev-mismatch` or `malformed`, with `expected_hash`/`actual_hash` or
`expected_prev`/`actual_prev`), which is what a CI gate should parse.

`summary` totals calls, tokens and cost, grouped by model, with the first and last line's `ts`:

```
usage ledger: /audit/usage.jsonl
calls: 4
tokens: input 480, output 120, cached 28
cost: unknown for all 4 call(s) (the provider reported none)
time: 1796971265 .. 1796971265 (unix seconds)
by model:
  model-a: calls=2 input_tokens=240 output_tokens=60 cached_tokens=14 cost_usd=unknown calls_without_cost=2
  model-b: calls=1 input_tokens=120 output_tokens=30 cached_tokens=7 cost_usd=unknown calls_without_cost=1
  model-c: calls=1 input_tokens=120 output_tokens=30 cached_tokens=7 cost_usd=unknown calls_without_cost=1
```

`export` refuses to invent data: jsonl re-emits the ledger's exact lines, CSV has the fixed
column order `ts,model,input_tokens,output_tokens,cached_tokens,cost_usd,status,duration_ms,error,prev,hash`,
and a missing value is an empty cell, never `0` and never `null`. `--since`/`--until` are
inclusive unix-second bounds; a line with no numeric `ts` cannot satisfy a time filter and is
excluded. Only data goes to stdout; the row count goes to stderr.

`hashchain check` is `verify` without the seal flags: for pipelines that hold the ledger but
not the key.

## Operations

- **One writer per ledger file.** The chain head is process-local precisely so an append is
  deterministic. Two gateways appending to the same path would fork the chain and `verify`
  would (correctly) report a break. Deployments give each session its own `ORBIT_AUDIT_FILE`,
  which is what the shipped manifests do.
- **Restart is supported.** At startup the gateway reads the last line's `hash` and continues
  from it (it prints `ledger chain continues from <hash>`).
- **A ledger that predates the chain, or whose last line is truncated/corrupt**, makes the
  gateway print a warning and start a new chain from genesis. `verify` then reports the
  boundary rather than pretending the old lines were chained. Archive or rotate such a file.
- **Rotation:** seal the current file, then move it aside and let the gateway start a fresh
  ledger. Do not edit the live file; appending is the only supported write.
- **Cost:** appending is O(1) per line (one SHA-256 over the line, under a lock so concurrent
  requests never chain to the same `prev`). `verify`, `summary` and `export` are O(n) with a
  single SHA-256 per line and no network. They currently read the whole file into memory
  (bytes plus parsed lines), which is fine for a session's ledger and is the place to change
  first for a very long-lived one.
- **A failed append never breaks forwarding** (unchanged from before): the error goes to
  stderr, the chain head stays at the last line actually written, and the next append chains
  to what is on disk.

## Tests

```
make audit-test        # cargo test in audit/ (25 unit tests) + tests/audit_tests.sh (93 checks)
make audit             # cargo build --release
make audit-musl        # static x86_64-unknown-linux-musl build
```

`tests/audit_tests.sh` drives a real `orbit-llm-gateway` against the scripted mock provider and
pins the end-to-end story: three calls verify; one changed number is reported on its line; a
deleted line breaks the join; a restarted gateway continues the chain; summary numbers match a
hand calculation; the CSV header and row count are stable; a sealed file that gains a byte, is
truncated, or is checked under the wrong key fails; sealing a broken chain is refused; and the
exit codes are 0/1/2 as above.

The Rust unit tests independently pin SHA-256 against FIPS 180-4 vectors, HMAC-SHA256 against
RFC 4231, and each of chain verification, tamper detection, deletion, CSV, summary and seal in
isolation.
