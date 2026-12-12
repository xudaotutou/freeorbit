# Deploying Limes

One human task is one **container pair** (two containers): the runtime (`limes`, which runs
the model loop) and the credential gateway (`limes-llm-gateway`, which holds the key). They
share a network namespace and nothing else. Several tasks are several pairs — the runtime has
no scheduler, so a deployment is a loop over pairs, not a service with a queue.

Two deployment manifests ship with the repository, plus an optional NetworkPolicy:

| file | runs where | verified how |
|---|---|---|
| [`deploy/compose.yaml`](../deploy/compose.yaml) | Docker Compose or `docker-compose` over podman | ran on AlmaLinux 9 + podman 5.8.2: the task completed, its file landed in the host workspace |
| [`deploy/kubernetes.yaml`](../deploy/kubernetes.yaml) | Kubernetes, or `podman play kube` without a cluster | schema-validated with `kubeconform -strict`, and run with `podman play kube`: both containers exited, the summary and the file were read back |
| [`deploy/networkpolicy.yaml`](../deploy/networkpolicy.yaml) | Kubernetes only, opt-in: `podman play kube` does not apply NetworkPolicy | not applied here; enforcement is the CNI's (see [Egress on Kubernetes](#egress-on-kubernetes-opt-in)) |
| [`deploy/secret.yaml`](../deploy/secret.yaml) | a template for the API key | never committed filled in |

`make check` re-checks the manifests against the runtime on every run: the key stays in the
gateway, the handshake is on both sides, capabilities are dropped everywhere — so they cannot
silently drift. `scripts/check-deploy-state.sh` is the narrow guard for the
state split described below: it fails if the agent's `LIMES_HOME` moves back under `/work`,
or if the `/state` mount disappears from either manifest.

Neither manifest was applied to a real Kubernetes cluster in this environment; the pod
manifest was exercised through `podman play kube`, which consumes the same Pod spec.

## Before the containers: what is in the workspace

The workspace is bind-mounted, so every file in it is readable by every command the model
runs. `container/run.sh` scans it first with `scripts/workspace-scan.sh`:

```bash
scripts/workspace-scan.sh /srv/project     # exit 1 if it finds something
STRICT=1 WORKDIR=/srv/project ./container/run.sh "..."   # refuse to start instead
```

It reports `.env*`, private keys, `.npmrc`/`.netrc`/`.pgpass`/`.git-credentials`, cloud
credential files, key material, unix sockets, and tokens embedded in `.git/config` remotes.
Compose and Kubernetes start containers directly, so there it is the operator's step — run
the scanner on `WORKDIR` before `docker compose up`, or on the directory you copy in.

Prefer a copy over a mount when the directory matters: `cp -a project /tmp/session && WORKDIR=/tmp/session`.

## Prerequisites

```bash
make image                     # ~2 minutes: musl binaries + Alpine image (~28 MB; GHCR has the exact size)
export LIMES_API_KEY=sk-...    # the key never enters the agent container
export LIMES_MODEL=gpt-4o-mini
```

The image has to exist where the runtime looks for it: locally for Compose and
`podman play kube` (`make image` builds `limes:dev`, which both manifests use by
default), in a registry or loaded with `kind load docker-image` for a cluster — in that case
change the two `image:` lines to your tag. The published v0.16.0 image stays under the
pre-rename GHCR package and is verified under the pre-rename cosign identity; the two
packages are separate, and [the rename](rename.md) has the mapping.

Mirroring it: the project is Apache-2.0, so keep the root `LICENSE` and `NOTICE` with a
redistribution — `NOTICE` carries the attribution and the bundled third-party licences (the
vendored async runtime, which keeps its own Apache-2.0 copy, and wasmtime).

## A session that needs version control

The shipping image has no `git` and no `jj`, so a session that needs local history runs a
second image. `make image-toolbox` builds `limes:toolbox` (~63 MB, manual only — not part
of `make image`, `make check` or a release): it is built **from the shipped image**, so the
runtime, entrypoint, uid and env are identical, with jj 0.48.0 added (static musl, tarball
pinned by sha256), deliberately **no git**, and `JJ_USER=agent` / `JJ_EMAIL=agent@localhost`
baked in. The missing git is the boundary, not an oversight: local
jj operations work (`jj git init --colocate` reads an existing git history with no git
binary; `status`, `diff`, `log`, `describe`, `new`, `absorb`, `bookmark`, `squash` and `undo`
are all native), while `clone`/`fetch`/`push` shell out to `git` and fail — no git binary and
no credential ever go into the sandbox, and publishing stays a platform step after the
session ([ADR 0007](adr/0007-tools-and-verification.md),
[operations](operations.md#version-control-in-a-session)).

In Compose, keep the gateway on the shipped image and give only the agent the toolbox image —
the minimal override pins one service:

```bash
make image image-toolbox
cat > /tmp/toolbox-agent.yaml <<'EOF'
services:
  agent:
    image: limes:toolbox
EOF
LIMES_TASK="record your changes with jj as you go" WORKDIR=/srv/project \
  docker compose -f deploy/compose.yaml -f /tmp/toolbox-agent.yaml up
```

The workspace is still `WORKDIR` at `/work` and session state is still `/state`. To use the
toolbox on a tree without starting a session at all:

```bash
podman run --rm -it --entrypoint /bin/bash -v "$PWD:/work" -w /work limes:toolbox -lc 'jj status'
```

Do not add a git binary or a credential to either image to make `push` work: the sandbox is a
trust boundary and the gateway is the only process that holds a secret, so publishing is a
platform step, not a capability inside the session.

## Compose: one host, one session

From the repository root:

```bash
mkdir -p workspace
docker compose -f deploy/compose.yaml up
```

That is the whole deployment. It ends by itself: the agent writes `/session/agent.done`
when its session finishes, and the gateway — which serves forever otherwise — exits when it
sees that file. To get the session's exit code as the command's exit code (for scripts):

```bash
docker compose -f deploy/compose.yaml up --abort-on-container-exit --exit-code-from agent
```

What each service is:

| service | holds | network |
|---|---|---|
| `gateway` | `LIMES_API_KEY`; listens on `127.0.0.1:18990` | its own address on the compose network |
| `agent` | the model loop and the model's `bash -lc` commands; no key | joins the gateway's namespace, so loopback only |

Session state is kept apart from the workspace, on two separate mounts:

| mount | holds |
|---|---|
| `${WORKDIR:-./workspace}` → `/work` (bind) | the project tree and everything the model writes |
| `limes_state` (Compose key `state`) → `/state` (named volume) | `LIMES_HOME`: transcripts, `meta.json`, logs |

The split is the point: `/work` is writable by the model's commands, so a session record kept
inside it could be rewritten by the model, and deleting the workspace would delete the record.
`limes_state` survives deleting `workspace/`; `docker compose down` keeps it, `down -v`
deletes it. The image has to own `/state` for uid 1000; with an image that does not, make the
fresh volume writable once:
`docker run --rm -v limes_state:/state alpine chown 1000:1000 /state`.

Knobs, all environment variables on the `up` line:

| variable | meaning | default |
|---|---|---|
| `LIMES_TASK` | the task text | "say hello and write it to hello.txt" |
| `WORKDIR` | host directory mounted at `/work` | `./workspace` (relative to `deploy/`) |
| `LIMES_MODEL` | model id | `gpt-4o-mini` |
| `LIMES_API_BASE`, `LIMES_API_STYLE` | provider base and shape (`openai`/`anthropic`) | OpenAI |
| `LIMES_MAX_TURNS`, `LIMES_MAX_COST` | ceilings; `LIMES_MAX_COST` is micro-dollars | unset |
| `AGENT_MEMORY`, `AGENT_CPUS` | container ceilings | `1g`, `1` |
| `LIMES_IMAGE` | image tag to run | `limes:dev` |
| `STRICT` | `1` makes the workspace scan refuse to start | unset (warn) |
| `LIMES_AGENT_SHA256` | pin the run's own component: a different file refuses to run | unset (accept) |
| `LIMES_HARNESSES` | extra loops an agent task may name, `name=path` comma-separated; the image ships `plan` at `/opt/limes/limes-harness-plan.component.wasm` | unset (only the run's own loop) |

`podman` instead of Docker: the file works through the Docker-compatible API, e.g.
`DOCKER_HOST=unix:///run/podman/podman.sock docker compose -f deploy/compose.yaml up`
(this is how it was verified). `podman-compose` is not tested.

### Where the results are

- the session's exit code (and its one-line summary on stdout),
- the session record on the `limes_state` volume, at `/state/sessions/<id>/` inside the
  container: `transcript.json`, `meta.json`, `log/tasks/index.jsonl`. It is outside `/work`,
  so deleting `workspace/` does not delete the record,
- whatever the model wrote into `workspace/`,
- `limes sessions` / `limes show <id>` against that `LIMES_HOME`, without starting the
  stack again:

  ```bash
  docker run --rm -e LIMES_HOME=/state -v limes_state:/state \
    --entrypoint limes limes:dev sessions
  ```

  The same volume can be mounted on the host and read with
  `LIMES_HOME=<mount> limes sessions` (or followed with `limes watch`), or copied out with a
  throwaway container.

## Kubernetes: one session, one Pod

The Pod has the same two containers. Containers in a Pod share a network namespace, which
is exactly what the gateway arrangement needs.

```bash
# 1. make the image reachable by the cluster
docker tag limes:dev registry.example.com/limes:0.16.0
docker push registry.example.com/limes:0.16.0
#    or, with kind:
#    kind load docker-image limes:dev
#    then edit both `image:` lines in deploy/kubernetes.yaml

# 2. the key, once
kubectl create secret generic limes-credentials \
  --from-literal=api-key="$LIMES_API_KEY"

# 3. run one session
kubectl apply -f deploy/kubernetes.yaml
kubectl logs -f limes-session -c agent
```

The Pod reaches `Succeeded` on its own: the agent writes `/session/agent.done` (an
`emptyDir` shared by the two containers) and the gateway exits when it appears. Without
that handshake a sidecar that serves forever would keep the Pod `Running` after the session
had finished.

The Pod carries the same split as Compose: `workspace` (`emptyDir` at `/work`) for the
project tree, `state` (`emptyDir` at `/state`, the agent's `LIMES_HOME`) for the session
record. `emptyDir` is deliberate for the state too — a session is one Pod, so its record
needs no life beyond the Pod, and moving a session to another node is `limes ship` /
`limes adopt` (a verified bundle), not a shared filesystem. Swap in a
`PersistentVolumeClaim` when records must outlive the Pod on this cluster.

Getting the work out:

```bash
kubectl cp limes-session:/work ./session-output -c agent
kubectl cp limes-session:/state ./session-record -c agent
kubectl logs limes-session -c gateway        # the gateway's own errors, if any
```

Keeping it beyond the Pod: replace either `emptyDir` with a `PersistentVolumeClaim` (both
have the lines to swap). For the memory ceiling, `emptyDir: { medium: Memory }` if you
prefer tmpfs semantics.

### As a Job instead of a bare Pod

A bare Pod is the one kind both `kubectl apply` and `podman play kube` accept. On a real
cluster you probably want a Job for completion tracking, retries and a deadline:

```yaml
apiVersion: batch/v1
kind: Job
metadata:
  name: limes-session
spec:
  backoffLimit: 0            # every retry spends tokens; retry only known-transient failures
  activeDeadlineSeconds: 1800
  template: <the Pod spec from deploy/kubernetes.yaml without its metadata>
```

A Job finishes when every container terminates, which is why the done-file handshake above
matters here too.

### Egress on Kubernetes (opt-in)

[`deploy/networkpolicy.yaml`](../deploy/networkpolicy.yaml) is an optional NetworkPolicy for
the session Pod: no ingress, and egress only to DNS plus public addresses. It excludes the
private ranges (`10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`, and IPv6 `fc00::/7`,
`fe80::/10`) and the cloud metadata address `169.254.169.254`, so a model command cannot
reach cluster-internal services or take node credentials, while DNS and the provider's public
endpoint still work:

```bash
kubectl apply -f deploy/networkpolicy.yaml
```

Three caveats decide whether it does anything. It is **opt-in** and separate from
`deploy/kubernetes.yaml` on purpose — that Pod manifest stays consumable by `podman play
kube`, which does not apply NetworkPolicy. **Enforcement is the CNI's**: a cluster whose
plugin does not implement NetworkPolicy accepts the object and enforces nothing. And if the
model endpoint is on a **private network**, its CIDR has to be added to the `except` list or
the session loses its provider. It has not been tested here on a cluster with an enforcing
CNI.

## The console (optional)

A session needs no console, and everything above works without one. The console is what turns
"one container per session" into something a person can drive: a JSON API over the sessions on
this machine, the browser UI as static files, and — if the deployment opts in — a launcher that
starts the containers itself.

```bash
export LIMES_CONSOLE_TOKEN="$(openssl rand -hex 32)"   # required; it refuses to start without
LIMES_LAUNCHER=none \
  LIMES_HOME=/var/lib/limes \
  LIMES_UI_DIST=ui/dist \
  limes-console                                          # listens on 127.0.0.1:18991
```

- **`LIMES_LAUNCHER=none` is the read-only default**: list, read, message, stop — but
  `POST /api/sessions` answers 501 and says why, so a console without a container runtime is
  still useful (and the browser shows that sentence verbatim).
- **`local`** starts the same two containers `container/run.sh` starts, through podman or
  docker; **`k8s`** creates one Pod per session with `kubectl`. Both need a provider key they
  can hand to the gateway and nowhere else: `LIMES_LAUNCHER_KEY_SECRET` (preferred) or
  `LIMES_PROVIDER_KEY_FILE`.
- **It holds no provider key itself** and decides nothing from model-written content; the
  security model is [ADR 0006](adr/0006-console-control-plane.md) and the options are in
  [console/README.md](../console/README.md) and [multi-user](multi-user.md).
- **Kubernetes**: `deploy/console.yaml` is the Deployment, ServiceAccount and the minimal Role
  (create/get/delete Pods in one namespace). It needs an image that contains the console and
  `kubectl`; the workspace image does not.
- The console is **single-replica by design**: `launches.jsonl` (who started what) lives on its
  own volume, so two replicas would have two answers.

## podman, no cluster

Two ways, both supported:

```bash
# the imperative one: it builds the same two containers with the same flags
LIMES_API_KEY=... ./container/run.sh "inspect this repository"

# the kube one: the same manifest, no cluster
sed "s|REPLACE_ME|$LIMES_API_KEY|" deploy/secret.yaml > /tmp/limes-secret.yaml
podman secret create limes-credentials /tmp/limes-secret.yaml
podman play kube deploy/kubernetes.yaml
podman logs limes-session-agent
podman play kube --down deploy/kubernetes.yaml
```

Podman needs the key as a Kubernetes `Secret` object, which is why `deploy/secret.yaml`
exists; `kubectl create secret` is not available without a cluster.

## What a deployment does not give you

- **Command egress is open.** The agent's container has a network so that the gateway (in the
  same namespace) can reach the provider; a model command can reach the same network. See
  [limitations](limitations.md) and [ADR 0004](adr/0004-execution-boundary.md). The runtime
  still has no per-command egress policy; the Pod-level NetworkPolicy above is a manifest an
  operator opts into, not a runtime guarantee.
- **The kernel is shared.** This is a container boundary, not a VM boundary.
- **The workspace is disposable; the session record is not.** In Compose the workspace is a
  bind mount while `LIMES_HOME` is the `limes_state` named volume; in Kubernetes they are two
  separate `emptyDir`s. Delete or replace `workspace/` and the record survives, so
  `limes sessions`, `show`, `ship` and `adopt` keep working. What does not survive is a
  replaced Pod's `emptyDir`, or a compose `down -v` — move a session with
  `limes ship` / `limes adopt` rather than with a shared filesystem.
- **No queue and no scheduler.** Four tasks are four pairs; the runtime will not grow one.

## Troubleshooting

| symptom | cause |
|---|---|
| the agent waits ~10 s then exits "no credential gateway at 127.0.0.1:18990" | the gateway container did not start; check its logs |
| gateway logs `Connection Failed` / `unreachable` and the agent reports a network error | the provider is not reachable from the container network (proxy, DNS, egress policy, or a wrong `LIMES_API_BASE` — it must be reachable from *inside* the deployment, not from your shell) |
| the stack hangs after the session's summary | the done file never appeared: check that both containers mount the same `/session` volume and have `LIMES_DONE_FILE` / `LIMES_GATEWAY_EXIT_FILE` set to the same path |
| `Permission denied` writing the workspace | the image runs as uid 1000; `chown 1000 workspace` or mount a volume that allows it |
| `Permission denied` writing `/state` (Compose) | the fresh named volume is root-owned and the image does not own `/state`; `docker run --rm -v limes_state:/state alpine chown 1000:1000 /state` |
| session records are gone after `docker compose down` | `down -v` deletes the `limes_state` volume along with the handshake volume; plain `down` keeps it |
| `the agent component does not match LIMES_AGENT_SHA256` | the image's component is not the one you pinned: check the image tag, or unset the pin |
| the Pod stays `Running` after the session ends | the gateway is still up — see the done-file row above |
