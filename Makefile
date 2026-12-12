# The toolchains live in the user's home on a dev box and in an image elsewhere. Putting
# the usual places on PATH here is what makes `make check` work from a plain shell; a
# missing tool still fails loudly on the first recipe line that needs it.
export PATH := $(HOME)/.moon/bin:$(HOME)/.local/bin:$(HOME)/.cargo/bin:$(PATH)

MOON ?= moon
WASMTOOLS ?= wasm-tools
WITBINDGEN ?= wit-bindgen
PODMAN ?= podman
DIST := dist
FIXTURES := tests/fixtures
CORE := $(DIST)/orbit-kernel.core.wasm
COMPONENT := $(FIXTURES)/orbit-kernel.component.wasm
GEN_WASM := kernel/_build/wasm/release/build/gen/gen.wasm
WIT := kernel/wit
AGENT_CORE := $(DIST)/orbit-agent.core.wasm
AGENT_COMPONENT := $(DIST)/orbit-agent.component.wasm
AGENT_WASM := kernel/_build/wasm/release/build/gen-agent/gen-agent.wasm
AGENT_WIT := kernel/wit-agent
# The `plan` harness: same world, different entry package, so a second component.
PLAN_CORE := $(DIST)/orbit-harness-plan.core.wasm
PLAN_COMPONENT := $(DIST)/orbit-harness-plan.component.wasm
PLAN_WASM := kernel/_build/wasm/release/build/gen-agent-plan/gen-agent-plan.wasm
# The console's own target directories, on the persistent disk rather than /tmp: a /tmp
# target directory is lost when the machine or container restarts, which turns the next
# build into a cold one (94 s measured). Override to keep several checkouts apart.
CONSOLE_TARGET ?= $(HOME)/.cache/freeorbit/target-console
CONSOLE_MUSL_TARGET ?= $(HOME)/.cache/freeorbit/target-console-musl

.PHONY: all kernel bindings test check check-imports clean image host host-musl host-run host-test host-agent smoke-model ui ui-check session-test gateway gateway-test run-hardened

all: kernel

# The kernel is a MoonBit WebAssembly component: wit-bindgen supplies the ABI, the
# compiler emits core wasm, and wasm-tools turns it into a component whose typed
# interface wasmtime can call without a custom host.
kernel:
	cd kernel && $(MOON) build --target wasm --release
	@mkdir -p $(DIST) $(FIXTURES)
	$(WASMTOOLS) component embed $(WIT) $(GEN_WASM) --encoding utf16 --output $(CORE)
	$(WASMTOOLS) component new $(CORE) --output $(COMPONENT)
	@printf 'built %s (%s bytes)\n' "$(COMPONENT)" "$$(wc -c < $(COMPONENT) | tr -d ' ')"
	$(WASMTOOLS) component embed $(AGENT_WIT) $(AGENT_WASM) --encoding utf16 --output $(AGENT_CORE)
	$(WASMTOOLS) component new $(AGENT_CORE) --output $(AGENT_COMPONENT)
	@printf 'built %s (%s bytes)\n' "$(AGENT_COMPONENT)" "$$(wc -c < $(AGENT_COMPONENT) | tr -d ' ')"
	$(WASMTOOLS) component embed $(AGENT_WIT) $(PLAN_WASM) --encoding utf16 --output $(PLAN_CORE)
	$(WASMTOOLS) component new $(PLAN_CORE) --output $(PLAN_COMPONENT)
	@printf 'built %s (%s bytes)\n' "$(PLAN_COMPONENT)" "$$(wc -c < $(PLAN_COMPONENT) | tr -d ' ')"

# Regenerate the typed bindings after editing kernel/wit/world.wit.
bindings:
	cd kernel && $(WITBINDGEN) moonbit wit/world.wit --out-dir . \
		--ignore-module-file --project-name freeorbit/kernel
	cd kernel && $(WITBINDGEN) moonbit wit-agent/world.wit --out-dir . \
		--ignore-module-file --project-name freeorbit/kernel --gen-dir gen-agent
	cd kernel && $(WITBINDGEN) moonbit wit-agent/world.wit --out-dir . \
		--ignore-module-file --project-name freeorbit/kernel --gen-dir gen-agent-plan
	@sh scripts/gen-abi-shim.sh

# The fast local loop: build both components and run every offline check. No container,
# no musl build, no Rust unless the host exists — seconds, not minutes.
# The suites inside `check` verify each other's files with each other's binaries: the exec
# record with `orbitd-audit`, the MCP bridge through the gateway. So the check target builds
# them, instead of hoping an earlier step did.
check: kernel gateway audit mcp
	@if [ ! -x host/target/release/orbitd ]; then echo "(no host build: run make host first)" >&2; exit 1; fi
	@sh tests/run_tests.sh
	@sh tests/host_tests.sh
	@sh tests/cli_tests.sh
	@sh tests/http_tests.sh
	@sh tests/llm_tests.sh
	@sh tests/gateway_ledger_tests.sh
	@sh tests/skills_tests.sh
	@sh tests/gateway_tests.sh
	@sh tests/deploy_tests.sh
	@sh tests/hygiene_tests.sh
	# The host's own unit tests (exec record, workspace, sessions). They were reachable only
	# by hand before, which is the same as not having them.
	@cd host && cargo test --release --lib --quiet
	@$(MAKE) --no-print-directory session-test
	@$(MAKE) --no-print-directory console-test
	@sh tests/workspace_tests.sh
	@sh tests/isolation_tests.sh
	@sh tests/capability_tests.sh
	@sh tests/harness_conformance.sh
	@sh tests/exec_log_tests.sh
	@$(MAKE) --no-print-directory mcp-test
	@$(MAKE) --no-print-directory audit-test
	@sh scripts/check_imports.sh
	@sh scripts/check-docs.sh
	@sh scripts/check-deploy-state.sh

test: kernel
	@sh tests/run_tests.sh

docs-check:
	@sh scripts/check-docs.sh

check-imports: kernel
	@sh scripts/check_imports.sh

# The embedded Rust host (ADR 0002): loads the same component in-process and calls its
# typed interface, with no wasmtime CLI and no wave encoding in between.
host: kernel
	cd host && cargo build --release

# The static Linux build that ships: no libc, no OpenSSL, no curl in the image.
MUSL_TARGET = x86_64-unknown-linux-musl
host-musl: kernel
	rustup target add $(MUSL_TARGET) >/dev/null
	cd host && CC_$(subst -,_,$(MUSL_TARGET))=musl-gcc \
		cargo build --release --target $(MUSL_TARGET)
	@printf 'built host/target/$(MUSL_TARGET)/release/orbitd (%s bytes, static)\n' \
		"$$(wc -c < host/target/$(MUSL_TARGET)/release/orbitd | tr -d ' ')"

host-run: host
	cd host && ORBIT_KERNEL=../$(COMPONENT) ./target/release/orbitd kernel version

# The agent runtime: the guest owns the loop, the host serves its imports. Offline with a
# scripted model, so it runs in CI without a key.
# The console UI: one static ES module, no Node, no bundler. `ui/dist/app.js` is what the
# console service serves; `ui/site/index.html` is the page that loads it.
ui:
	cd ui && $(MOON) build --target js --release
	@mkdir -p ui/dist
	@cp ui/_build/js/release/build/src/src.js ui/dist/app.js
	@cp ui/site/index.html ui/dist/index.html
	@printf 'built ui/dist/app.js (%s bytes)\n' "$$(wc -c < ui/dist/app.js | tr -d ' ')"

# The UI compiles against a pre-1.0 dependency chain that is sensitive to the moonc version.
# Separate from `check` so a toolchain bump shows up as one failed target, not a mystery.
ui-check:
	cd ui && $(MOON) check --target js

# The shared session reader, with no UI dependency: the console API and `orbitd watch` parse
# a session's meta, transcript and task ledger through the same crate.
session-test:
	cd session && cargo test

# The console control plane (ADR 0006): a read-mostly JSON API over the same session reader
# the host uses, plus the static UI. It holds no provider key and refuses to start without
# ORBIT_CONSOLE_TOKEN. Its own target directory keeps it out of the host/ build.
#
# The release profile carries LTO and `codegen-units = 1`, so a release relink costs ~40 s
# (measured) even when one line changed: that is the shipping build, not the inner loop.
# Use `console-check` while editing and `console-dev` when a debug binary is needed.
.PHONY: console console-dev console-check console-test console-musl

console:
	cd console && CARGO_TARGET_DIR=$(CONSOLE_TARGET) cargo build --release
	@printf 'built $(CONSOLE_TARGET)/release/orbitd-console (%s bytes)\n' \
		"$$(wc -c < $(CONSOLE_TARGET)/release/orbitd-console | tr -d ' ')"

# The development loop: type-check the API without linking it. Sub-second after the first
# run, so it is cheap enough to run after every edit.
console-check:
	cd console && CARGO_TARGET_DIR=$(CONSOLE_TARGET) cargo check

# A debug binary for running the service by hand: no LTO, no codegen-units=1.
console-dev:
	cd console && CARGO_TARGET_DIR=$(CONSOLE_TARGET) cargo build
	@printf 'built $(CONSOLE_TARGET)/debug/orbitd-console (%s bytes)\n' \
		"$$(wc -c < $(CONSOLE_TARGET)/debug/orbitd-console | tr -d ' ')"

console-test:
	cd console && CARGO_TARGET_DIR=$(CONSOLE_TARGET) cargo test

# The same static-Linux promise as host-musl. The dependency tree is pure Rust, so this needs
# no OpenSSL and no C library beyond the linker.
console-musl:
	rustup target add $(MUSL_TARGET) >/dev/null
	cd console && CARGO_TARGET_DIR=$(CONSOLE_MUSL_TARGET) \
		cargo build --release --target $(MUSL_TARGET)
	@printf 'built $(CONSOLE_MUSL_TARGET)/$(MUSL_TARGET)/release/orbitd-console (%s bytes, static)\n' \
		"$$(wc -c < $(CONSOLE_MUSL_TARGET)/$(MUSL_TARGET)/release/orbitd-console | tr -d ' ')"

# Real-model smoke test: skipped unless ORBIT_API_KEY (and ORBIT_MODEL) are set, so the
# offline loop and CI stay key-free. Never a build step; run it by hand when a key exists.
smoke-model: host
	@sh tests/model_smoke.sh

host-test: kernel host
	@sh tests/host_tests.sh
	@sh tests/cli_tests.sh
	@sh tests/llm_tests.sh
	cd host && cargo test --release --test concurrency

# The credential gateway: it holds the provider key so the sandbox does not have to.
# Written in MoonBit and built natively with -static, so the image gains one self-contained
# file (~1.6 MB) and no runtime. It forwards HTTP and decides nothing.
MOONCC := $(CURDIR)/scripts/mooncc
GATEWAY := gateway/orbit-llm-gateway

gateway:
	cd gateway && MOON_CC=$(MOONCC)/cc MOON_AR=$(MOONCC)/ar \
		$(MOON) build gateway.mbtx --target native --release
	cp gateway/_build/gateway.mbtx/native/release/build/single/single.exe $(GATEWAY)
	chmod 755 $(GATEWAY)
	@printf 'built %s (%s bytes, static)\n' "$(GATEWAY)" "$$(wc -c < $(GATEWAY) | tr -d ' ')"

gateway-test: gateway host
	@sh tests/gateway_tests.sh

# The usage ledger: the gateway sees every model response, so the lines it appends are the
# authoritative record of what a session spent -- nothing the model can write can rewrite
# them. Needs only the gateway binary and python3 for the mock provider.
.PHONY: gateway-ledger-test
gateway-ledger-test: gateway
	@sh tests/gateway_ledger_tests.sh

# The audit side of that ledger: an independent Rust verifier for the hash chain the gateway
# writes (`verify`, `summary`, `export`, `seal`). It is a separate implementation on purpose --
# the writer and the checker do not share code -- and `make audit-test` drives a real gateway
# through tampering, deletion, restart and sealing. Static for the same reason as the host:
# it ships as a file, not a dependency tree.
.PHONY: audit audit-test audit-musl
audit:
	cd audit && cargo build --release
	@printf 'built audit/target/release/orbitd-audit (%s bytes)\n' \
		"$$(wc -c < audit/target/release/orbitd-audit | tr -d ' ')"

audit-musl:
	rustup target add $(MUSL_TARGET) >/dev/null
	cd audit && cargo build --release --target $(MUSL_TARGET)
	@printf 'built audit/target/$(MUSL_TARGET)/release/orbitd-audit (%s bytes, static)\n' \
		"$$(wc -c < audit/target/$(MUSL_TARGET)/release/orbitd-audit | tr -d ' ')"

audit-test: audit gateway
	cd audit && cargo test
	@sh tests/audit_tests.sh

# The MCP client (Phase 1): `orbit-mcp list` reads the mounted catalog, `orbit-mcp call`
# posts one JSON-RPC tools/call through the credential gateway. The model runs it inside
# the sandbox, so it holds no credential and speaks only loopback HTTP.
.PHONY: mcp mcp-musl mcp-test
mcp:
	cd mcp && cargo build --release
	@printf 'built mcp/target/release/orbit-mcp (%s bytes)\n' \
		"$$(wc -c < mcp/target/release/orbit-mcp | tr -d ' ')"

# The same static-Linux promise as the host and the console: the binary is COPYd into the
# image, so it must not need a libc.
mcp-musl:
	rustup target add $(MUSL_TARGET) >/dev/null
	cd mcp && cargo build --release --target $(MUSL_TARGET)
	@printf 'built mcp/target/$(MUSL_TARGET)/release/orbit-mcp (%s bytes, static)\n' \
		"$$(wc -c < mcp/target/$(MUSL_TARGET)/release/orbit-mcp | tr -d ' ')"

# Offline and key-free: a python mock MCP server, a real gateway that holds the fake
# credential, and the real client on loopback. Also runs the crate's unit tests.
mcp-test: gateway mcp
	@sh tests/mcp_tests.sh
	cd mcp && cargo test --release

# One session, credential outside the sandbox, hardened container. TASK=... WORKDIR=...
run-hardened: host-musl gateway
	@IMAGE=$(IMAGE) WORKDIR=$(WORKDIR) TASK="$(TASK)" SESSION="$(SESSION)" \
		sh container/run.sh "$(TASK)"

# Run one task with the embedded runtime. WORKDIR is where the agent's commands run.
WORKDIR ?= $(CURDIR)
host-agent: host
	@ORBIT_AGENT_COMPONENT=$(abspath $(AGENT_COMPONENT)) ORBIT_WORKDIR=$(WORKDIR) \
		host/target/release/orbitd run $(if $(SESSION),--session $(SESSION)) "$(TASK)"

image: kernel host-musl gateway mcp-musl audit-musl
	$(PODMAN) build -t freeorbit:dev -f container/Containerfile .

# The shipped image plus jj: a variant of the runtime, not a second one. It is built FROM
# `freeorbit:dev`, so it depends on `image` and inherits the component, the entrypoint, the
# uid and the hardening. Manual only -- not in `all`, `check` or the release path, because a
# session that wants version control should opt in to it. See container/Containerfile.toolbox
# and ADR 0007 for what it can and cannot do without git.
.PHONY: image-toolbox
image-toolbox: image
	$(PODMAN) build --build-arg BASE=freeorbit:dev -t freeorbit:toolbox -f container/Containerfile.toolbox .

clean:
	rm -rf $(DIST)
	cd kernel && $(MOON) clean
