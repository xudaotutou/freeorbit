# Verification

Everything below is offline: no network, no model API, no container.

```bash
make check   # 818 shell checks + 215 Rust tests, all offline
```

The two totals are the only counts published here, and `scripts/check-docs.sh` fails if README
and this page disagree with them. Every shell suite prints one `ok` line per check, so the
split is visible in the output instead of being repeated in prose where it would rot. The
sections below say what each suite covers, not how many lines it prints.

- **Protocol and loop checks**: the kernel fixture's ABI and zero imports, action
  validation and clamping, batch validation (empty, oversized, missing shell, timeout
  clamping), background flags and the `job` action (ops, ids, timeout clamping), typed
  rejections, UTF-8 and quotes across the ABI, the full loop against a scripted model,
  budget stops, session resume, `ship`/`adopt` between two nodes.
- **The host suite**, including the cancellation checks: the guest loop really runs commands,
  its output reaches the transcript the guest keeps, a prose reply is rejected inside the loop
  and the loop continues, the meter charges reported usage, a turn-budget stop is a typed
  failure, a batch of two 1 s commands finishes in ~1.15 s with both results in one turn, a
  timed-out command's whole process group is killed, and background tasks behave: handle
  returned without blocking, poll/wait report the real state, the log carries output, `cancel`
  and the per-task deadline kill the group, a session reclaims its tasks, an unknown id is an
  error, and the concurrency cap holds. A resumed session still reports how a finished task
  ended, a task the process died in the middle of is reported as unfinished rather than
  unknown, and a sub-agent cancelled the moment it was spawned ends as cancelled instead of
  running on. A resumed session keeps its start time and accumulates its turns and spend, an
  interrupt exits 130, records `interrupted`, and stops the in-flight command's whole group;
  and a `setsid` escapee is reclaimed by the subreaper sweep without touching a running job,
  the escapee is reclaimed right after its deadline rather than at session end, every
  observation carries the status footer, and the model's own edit to its transcript survives
  the session, and a sub-agent gets its own session directory, can be waited on or cancelled,
  cannot nest past the cap, and is stopped when its parent ends. A command with `stop_on`
  stops on the pattern (0.6 s for a 10 s loop), leaves nothing behind, and runs to completion
  when the pattern never appears. The human channel is covered here too: a command no longer
  sees `$LIMES_INBOX`, writing through it fails, a decoy path exported by the deployment is
  not inherited, and a message written to the isolated inbox still reaches the model.
- **The harness set.** The host suite loads a second component
  (`LIMES_HARNESSES`), proves both loops run in one session with the same seven imports,
  proves each child's prompt describes the loop it actually runs, that the task ledger records
  which harness ran which subtask, and that a run without the variable offers only its own loop.
  The session records are checked too: the root names `minimal`, each child names its own
  harness, and each `component_sha256` equals the digest of the component file that ran.

- **Harness-conformance checks**: the same script runs against both shipped loops and
  asserts the runtime's promises hold on either — the status footer the prompt promises, the
  human channel, the terminal `done`, the record naming the loop, the ceiling stopping it, and
  a prompt that describes the policy it actually runs (plus the plan checkpoint landing on its
  cadence and not on the minimal loop).

- **Capability checks**: the boundary is measured, not assumed — a command under a
  different identity cannot read the provider key or another session's state, a closed
  loopback port is refused, an agent task without a harness (or with one this run does not
  offer) is refused with the offered set named, and a shell task may not name one. Four
  postures the runtime does not itself enforce (same-uid `/proc`, cross-session files, no
  egress policy, and the unauthenticated loopback gateway) print as explicit gaps, and
  `CAPABILITY_STRICT=1` turns them into failures.

- **The CLI suite**: one run one session, `sessions`/`show`, the refusal of a second task,
  session ids that try to leave the sessions directory (including one arriving inside a bundle,
  which must be refused *and* must leave the directory it named untouched), an error naming its
  cause rather than only its action, `show` printing a readable time, and the stdout-is-the-
  summary / stderr-is-progress split with `LIMES_QUIET=1` silencing the latter,
  `ship`/`adopt` including a damaged bundle, one-owner-per-session locking, `prompt`/`version`
  coming from the component, `sessions --json` being parseable, `doctor` naming where the credential
  lives (and warning when the model can read it), and the component pin: a wrong
  `LIMES_AGENT_SHA256` refuses to start (naming the pin), the right one runs, and `doctor`
  prints the hash.
- **The HTTP surface**, against a local mock endpoint: request shape, usage decoding, errors.
- **The model layer**: a 429 is retried and `Retry-After` honoured, a 400 is not
  retried and is classified, a truncated reply becomes a correction instead of a dead run, a
  context overflow makes the guest trim and recover, the Anthropic shape sends `system` at
  the top level with `max_tokens` and reads its blocks/usage, and `limes models` reports the
  endpoint's context windows.
- **Workspace hygiene**: the scanner catches `.env*`, private keys, `.npmrc`,
  `.git-credentials`, key material and a token in `.git/config`; it stays silent on a clean
  tree, skips `node_modules`, and `container/run.sh` actually consults it (pinned, because a
  scanner nobody calls is a library).
- **Deployment**: the manifests agree with the runtime — the key is in the
  gateway and never in the agent, the agent is keyless, the done-file handshake is on both
  sides with one shared volume, every container drops all capabilities, the Pod does not
  automount a service-account token, the opt-in NetworkPolicy selects that Pod and excludes
  the cloud metadata address, no literal key is committed, and no deployment doc claims the
  session record cannot be rewritten.
- **Deployment state** (`scripts/check-deploy-state.sh`): every shipped manifest keeps
  the session record under `/state` and the workspace at `/work` (including the read-only
  ephemeral compose override), the state volume is declared where the host needs it, and the
  agent's side of the done-file handshake is intact.
- **The credential gateway**: the key is added by the gateway and absent from the
  agent, an OpenAI body carries the injected tags, the Anthropic shape gets `x-api-key` and
  a version header, a 429 is passed through rather than retried twice, an unreachable
  provider is a 502 with no credential in the body, `/v1/models` is forwarded with the
  credential, `/health` answers, an unknown path is a 404, a gateway with no key refuses to
  start, a run with no key and no gateway fails with a message naming the alternative, the
  same run completes through the gateway, `doctor` says where the key lives without printing
  it, and a one-shot deployment can finish: the gateway exits when the session's done file
  appears instead of serving forever.
- **Skills**: a catalog is scanned into `<session>/skills/index.json` with names,
  descriptions and absolute paths; a missing or unreadable catalog is a soft failure that
  never stops a run; a directory without a `SKILL.md` or a broken frontmatter falls back to
  the directory name; the prompt names the index exactly once and contains no skill content.
- **The credential-gateway ledger**: one line per forwarded call in both provider
  shapes, a failure line with the status and no tokens, a discovery or health call that
  writes nothing, `LIMES_AUDIT_FILE=""` disabling the ledger, and ten concurrent requests
  producing ten whole JSON documents with no interleaving.
- **The disposable workspace**: the copy is what commands see, the source tree is
  byte-identical afterwards, a same-size edit is still detected, `--apply` carries edits and
  deletions back, `LIMES_EPHEMERAL=1` does the same as the flag, a missing source refuses to
  run rather than editing the wrong tree, and version-control metadata is handled
  deliberately: jj's machine-local `.jj/` is not copied, `.git/` is kept so history inspection
  can be the task, and the diff ignores both.
- **Process isolation** (`tests/isolation_tests.sh`): `limes doctor` reports which
  command-isolation mode is active, a host that forbids nested namespaces degrades to the
  shared PID namespace and says so, `LIMES_ISOLATE_COMMANDS=0` forces the old behaviour, a
  forced-off command still sees the shared process tree, and the deadline still kills the
  whole group under isolation.
- **The exec record** (`tests/exec_log_tests.sh`): every command the host starts appends
  one hash-chained line to `<session>/exec.jsonl` (one line per command, the exit code, the
  workdir, `stopped_early`, sequence numbers from one, genesis as the first `prev`); the
  independent `limes-audit` verifier accepts the chain and reports a rewritten command at the
  line it happened; a resumed run appends instead of truncating; `LIMES_EXEC_LOG` moves the
  record; an unwritable record does not fail the session; and the timeline shows the command
  with its exit code and duration.
- **MCP**: `limes-mcp list` and `call`, the JSON-RPC body the upstream really
  receives, a bearer key injected by the gateway and never visible to the client, an
  unconfigured server refused before any upstream call, and every MCP call appearing in the
  ledger as `mcp:<server>/<tool>`.
- **Audit**: a real gateway and mock provider produce a ledger whose chain
  `limes-audit verify` accepts; changing one digit or deleting a line is reported at the
  line it happened; the chain continues across a gateway restart; `summary` totals match;
  CSV export has a stable column order; and `seal` catches the tail truncation a chain cannot.
- **Rename check** (`scripts/check-names.sh`): every current file says Limes — no pre-rename
  product, binary or environment-variable name outside the historical places
  [docs/rename.md](rename.md) lists; the guard exists so a copy-paste cannot bring the old
  name back.
- **The console suite** (unit and integration tests): the API's auth
  split (data needs the token, the page shell does not, 401 before 404), id and static-path
  traversal refusal, the two writes only, no provider key in the crate, per-owner ownership
  and quotas, and — with a stub container runtime — the launcher's argv: state and workspace
  mounts, `LIMES_HOME=/state`, and no key in the agent's command line or environment.
- **The UI wire test** (`node ui/test/wire.test.mjs`, jsdom): the token form, the
  `Authorization` header, `sessionStorage` instead of the URL, the incremental `?since=`
  poll, and a 401 returning to the token form.
- Plus the Rust integration tests (`cargo test --test concurrency`): two sessions in one
  process overlap (1.68 s for two 1.5 s sessions), six sessions share one bounded thread pool
  (~1.4 s, thread count unchanged — the property sub-agents will depend on), and a session
  has exactly one owner. These run in CI rather than in `make check`.

Every shell suite above is wired into `make check`; none is a side script someone has to
remember. The Rust tests are run by the same target (`host --lib`, `session`, `console`, `mcp`,
`audit`), so a change that breaks one fails the loop. The one deliberate exception is the UI
wire test: it needs node/jsdom and the MoonBit toolchain, so CI runs `make ui-check` and
`node ui/test/wire.test.mjs` on every change instead.

The offline suite never calls a model. For that there is `make smoke-model`: one small
self-checking task (the agent must write a file) against a real OpenAI-compatible endpoint.
It skips unless `LIMES_API_KEY` and `LIMES_MODEL` are set, so CI and the local loop stay
key-free. Verified against the Nous Portal's free model `upstage/solar-mini-4-5:free`
(2 turns, $0, `hello.txt` written, record done with a finish time).

The container is verified two ways: by the `release` workflow on a tag (green on `v0.16.0` — it
builds the musl binaries and both components, runs `version` and `doctor`, runs an offline
session, and checks that the gateway refuses to start without a credential), and by hand on an AlmaLinux 9 host
with podman 5.8.2 — `version`, `doctor`, a scripted session, a background task, a keyless
session through the gateway, and the hardened flag set.
