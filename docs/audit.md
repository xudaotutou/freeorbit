# The usage ledger: a hash chain, and what it proves

Status: implemented — gateway hash chain with optional owner attribution, `audit/` verifier,
`tests/audit_tests.sh`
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

The same call with `ORBIT_LEDGER_OWNER=alice` — the only difference is one optional field:

```json
{"ts":1796971265,"model":"model-a","owner":"alice","input_tokens":120,"output_tokens":30,"cached_tokens":7,"cost_usd":null,"status":200,"duration_ms":2,"prev":"0000000000000000000000000000000000000000000000000000000000000000","hash":"…"}
```

- The field order is part of the format: `ts`, `model`, an **optional** `owner`,
  `input_tokens`, `output_tokens`, `cached_tokens`, `cost_usd`, `status`, `duration_ms`, an
  optional `error`, then `prev`, then `hash`. A line with the same values in another order is a
  different line.
- `owner` is present only when the gateway's `ORBIT_LEDGER_OWNER` is non-empty, and lives
  between `model` and `input_tokens`. When it is absent the line is byte-for-byte the old
  format, so a ledger written before this field existed still verifies (and this verifier
  accepts both shapes; see "Owner attribution" below).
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

## Owner attribution: who spent

The ledger's basic question is "what did this session spend". The per-user question —
"what did *Alice* spend" — needs one more dimension, and the gateway has exactly one fact to
give it: the environment variable `ORBIT_LEDGER_OWNER`.

- **The gateway copies it into every line** (successes and failures alike, and MCP
  tool-call lines too), as the optional `owner` field between `model` and `input_tokens`.
  Empty, whitespace-only or unset means no field at all: old ledgers, and ledgers written by a
  gateway with no owner configured, are unchanged and still verify.
- **It is one field, not a chain change.** `owner` is ordinary field content inside the hashed
  body: it changes the line's hash, so editing or stripping it breaks the chain at that line
  like any other byte change. `prev`/`hash` computation, position and the genesis constant are
  untouched.
- **It is attribution, not authentication.** The gateway has no idea who set the variable. A
  gateway started with `ORBIT_LEDGER_OWNER=bob` writes `bob` for every call it forwards; a
  modified gateway can write any name on any line. The chain proves the label was not edited
  after the fact — it does **not** prove the label was true when written. Treat `owner` as
  "what the deployment claimed", which is exactly what a quota is enforced against, and put
  real authentication (console tokens, session ids) in front of the process that sets it.
  A deployment that gives each session its own gateway process with
  `ORBIT_LEDGER_OWNER=<user>` gets an attributable per-user ledger; one that lets callers set
  the variable themselves gets decoration.
- Deployment constraint unchanged: **one writer per ledger file**. Owner attribution is a
  field, not a second writer; a shared ledger still needs a single gateway process.

The auditor groups by that field:

- `orbitd-audit summary` prints a `by owner` section after `by model` (and `by_owner` in
  `--json`). Lines with no owner — an old ledger, or a gateway started without the variable —
  are grouped under the reserved name **`unowned`**, visibly apart from any real owner.
  `summary --by-owner` is accepted as an explicit spelling of the same view.
- `orbitd-audit spend --owner <name>` totals one owner: the sum of the `cost_usd` values the
  provider reported, how many of that owner's calls reported no cost at all (so `$0` from a
  provider that prices nothing is never mistaken for "free"), the call count and the tokens.
  An owner with no lines is a zero total and exit 0, not an error.
- `export --format csv` has an `owner` column and writes an empty cell for a line without one.

## Reading a ledger: the numbers are gated on the chain

`summary`, `spend` and `export` verify the chain **before** they report anything. If a line's
bytes changed, a line was removed, or links do not join, they print the break, exit `1` and
produce no numbers — because a total computed from a ledger that fails its own check looks
exactly like a true total, which is the worst shape a reporting tool can have. This was not
always so: they used to parse the file and print a confident `input 999999` with exit 0.

`--allow-broken` is the explicit forensic override: it prints the break to stderr, says the
totals are not evidence, and reads the file anyway (the JSON output carries
`"chain": "broken"` instead of `"ok"`). Use it when you are investigating, not when you are
reporting.

## When the ledger cannot be written

By default a gateway that cannot append a line keeps serving and says so on stderr: a full disk
should not stop a running session, and the money for that call has already been spent either
way.

That default has a cost: the call is paid for and never recorded, and the chain still verifies
because the line simply does not exist (see "does not prove completeness"). A deployment where
the record is the point can ask for the opposite:

```sh
ORBIT_AUDIT_STRICT=1   # refuse a call whose ledger line could not be written (HTTP 500)
```

Strict mode answers `500` with the reason instead of the provider's reply. The provider was
already called, so it does not undo the spend; it stops the *next* call from being invisible and
makes the failure impossible to miss. MCP calls are ledgered the same way and honour the same
setting.

## The exec record: what actually ran

The ledger answers "how much was spent". It does not answer "what did it do on my machine" —
the transcript is the model's own memory (it may rewrite it), and `meta.json` records the
outcome, not the commands. So the host also keeps its own record.

Every command the host starts appends one line to `<session>/exec.jsonl` (`ORBIT_EXEC_LOG`
moves it):

```json
{"ts":1796998992,"seq":1,"kind":"exec","shell":"printf hi > a.txt && cat a.txt","workdir":"/work","exit":0,"duration_ms":14,"truncated":false,"stopped_early":false,"prev":"0000…","hash":"3f63…"}
```

- `kind` is `exec` (one command), `batch` (execute-many) or `background` (a task's spawn; the
  task's own log has the outcome).
- `stopped_early` marks a command that `stop_on` cut short, so it is not mistaken for a
  failure, and `truncated` marks one whose output was capped.
- Sub-agents write their own `<session>/agents/<name>/exec.jsonl`; the timeline a person reads
  merges them (prefixed `[agent-N]`), sorted by the record's own timestamp.
- The format is the ledger's: `prev`/`hash` at the end of each line, SHA-256 over the line's
  bytes. So the same tool checks it — `orbitd-audit verify <session>/exec.jsonl` works
  unchanged, and reports a rewritten command at the line it happened.

```sh
orbitd-audit verify "$ORBIT_HOME/sessions/<id>/exec.jsonl"
orbitd-audit verify "$ORBIT_HOME/sessions/<id>/agents/agent-1/exec.jsonl"
```

**What it proves, and what it does not.** The transcript is what the model says happened; this
is what the host saw happen, written by the host as the command ran, and it is what the
console (and `orbitd watch`) show. The chain makes an edit visible: changing a command,
removing a line or reordering them breaks at that line.

It is **not** proof against a hostile model. The host and the model's commands share one
container and one uid, and the file is in the session directory (which must be writable, since
the transcript lives there). A model that deliberately rewrites `exec.jsonl` can — and can
rewrite the transcript too. So this closes the "we keep nothing" hole and catches accidental
damage and after-the-fact edits; actual accountability needs the executor outside the sandbox,
which is [ADR 0004](adr/0004-execution-boundary.md)'s second boundary, deliberately not built
until one of its triggers fires.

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
- **Attribution.** The optional `owner` field records the label the gateway was configured
  with — which is only as trustworthy as that process's configuration, because nothing in the
  line proves who set the environment variable. The chain proves the label was not edited
  afterwards; it does not prove it was true when written. See "Owner attribution" above.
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

The three reporting commands exit `0` when the chain verified, `1` when it did not (and
`--allow-broken` was not given, or the read itself failed a check), and `2` for a usage or I/O
error. `verify` uses the same codes.

## Commands

```
orbitd-audit verify <usage.jsonl> [--json] [--seal <file.seal> --key-file <key>]
orbitd-audit hashchain check <usage.jsonl> [--json]     # chain only, no seal options
orbitd-audit summary <usage.jsonl> [--json] [--by-owner] [--allow-broken]
orbitd-audit spend <usage.jsonl> --owner <name> [--json] [--allow-broken]
orbitd-audit export <usage.jsonl> --format jsonl|csv [--since <unix-seconds>] [--until <unix-seconds>] [--model <name>] [--allow-broken]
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

`summary` totals calls, tokens and cost, grouped by model and by owner, with the first and last
line's `ts`. Lines with no owner are the reserved `unowned` bucket:

```
usage ledger: /audit/usage.jsonl
calls: 4
tokens: input 480, output 120, cached 28
cost: $0.000420 over 1 priced call(s); 3 call(s) reported no cost
time: 1796971265 .. 1796971265 (unix seconds)
by model:
  model-a: calls=2 input_tokens=240 output_tokens=60 cached_tokens=14 cost_usd=unknown calls_without_cost=2
  model-b: calls=1 input_tokens=120 output_tokens=30 cached_tokens=7 cost_usd=0.000420 calls_without_cost=0
  model-c: calls=1 input_tokens=120 output_tokens=30 cached_tokens=7 cost_usd=unknown calls_without_cost=1
by owner (missing owner = unowned, attribution only):
  alice: calls=3 input_tokens=360 output_tokens=90 cached_tokens=21 cost_usd=0.000420 calls_without_cost=2
  bob: calls=1 input_tokens=120 output_tokens=30 cached_tokens=7 cost_usd=unknown calls_without_cost=1
```

In `--json`, the same grouping is `by_owner`: an object keyed by owner name, with the same
totals shape as `models` and the reserved key `unowned` for unattributed lines.

`spend` is the per-owner view: the sum of the costs the provider reported for that owner's
calls, how many of those calls reported no cost at all, the call count and the tokens. An owner
with no lines is `$0.000000` and exit 0. The reserved name `unowned` totals the lines with no
owner.

```
$ orbitd-audit spend /audit/usage.jsonl --owner alice
usage ledger: /audit/usage.jsonl
owner: alice
calls: 3
tokens: input 360, output 90, cached 21, total 471
cost: $0.000420 over 1 priced call(s); 2 call(s) reported no cost
```

`export` refuses to invent data: jsonl re-emits the ledger's exact lines, CSV has the fixed
column order
`ts,model,owner,input_tokens,output_tokens,cached_tokens,cost_usd,status,duration_ms,error,prev,hash`
(`owner` is column three, mirroring its position in the line; a line without one has an empty
cell), and a missing value is an empty cell, never `0` and never `null`. `--since`/`--until`
are inclusive unix-second bounds; a line with no numeric `ts` cannot satisfy a time filter and
is excluded. Only data goes to stdout; the row count goes to stderr.

`hashchain check` is `verify` without the seal flags: for pipelines that hold the ledger but
not the key.

## Operations

- **One writer per ledger file.** The chain head is process-local precisely so an append is
  deterministic. Two gateways appending to the same path would fork the chain and `verify`
  would (correctly) report a break. Deployments give each session its own `ORBIT_AUDIT_FILE`,
  which is what the shipped manifests do.
- **Multi-user attribution:** give each user's gateway/session its own
  `ORBIT_LEDGER_OWNER=<user>` (and, as above, its own ledger file). `summary` then shows one
  `by owner` row per user and `spend --owner` totals one of them. This is the ledger's side of
  a per-user quota; enforcement needs the console/session side to agree on the same name. A
  ledger from a single no-owner gateway remains valid and groups under `unowned`.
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
make audit-test        # cargo test in audit/ (30 unit tests) + tests/audit_tests.sh (163 audit checks)
make audit             # cargo build --release
make audit-musl        # static x86_64-unknown-linux-musl build
make gateway-ledger-test   # tests/gateway_ledger_tests.sh (the writer's field-level contract)
```

`tests/audit_tests.sh` drives a real `orbit-llm-gateway` against the scripted mock provider and
pins the end-to-end story: three calls verify; one changed number is reported on its line; a
deleted line breaks the join; a restarted gateway continues the chain; summary numbers match a
hand calculation; the CSV header and row count are stable; a sealed file that gains a byte, is
truncated, or is checked under the wrong key fails; sealing a broken chain is refused; the
exit codes are 0/1/2 as above; and — with two gateways configured with different owners — the
`owner` field survives verification, `summary` groups by owner with `unowned` for lines
without one, `spend --owner` matches a hand calculation (including a priced call), and the CSV
owner column is stable.

`tests/gateway_ledger_tests.sh` pins the writer's field contract: ten fields without an owner,
eleven with one (twelve on a failure line, which additionally carries `error`), with `owner`
third, between `model` and `input_tokens`.

The Rust unit tests independently pin SHA-256 against FIPS 180-4 vectors, HMAC-SHA256 against
RFC 4231, and each of chain verification, tamper detection, deletion, owner parsing, by-owner
aggregation, spend, CSV, summary and seal in isolation.
