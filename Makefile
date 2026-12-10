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

.PHONY: all kernel bindings test check check-imports clean image host host-musl host-run host-test host-agent smoke-model tui tui-test gateway gateway-musl gateway-test run-hardened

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

# Regenerate the typed bindings after editing kernel/wit/world.wit.
bindings:
	cd kernel && $(WITBINDGEN) moonbit wit/world.wit --out-dir . \
		--ignore-module-file --project-name freeorbit/kernel
	cd kernel && $(WITBINDGEN) moonbit wit-agent/world.wit --out-dir . \
		--ignore-module-file --project-name freeorbit/kernel --gen-dir gen-agent
	@sh scripts/gen-abi-shim.sh

# The fast local loop: build both components and run every offline check. No container,
# no musl build, no Rust unless the host exists — seconds, not minutes.
check: kernel gateway
	@if [ ! -x host/target/release/orbitd ]; then echo "(no host build: run make host first)" >&2; exit 1; fi
	@sh tests/run_tests.sh
	@sh tests/host_tests.sh
	@sh tests/cli_tests.sh
	@sh tests/http_tests.sh
	@sh tests/llm_tests.sh
	@sh tests/gateway_tests.sh
	@sh tests/deploy_tests.sh
	@sh tests/hygiene_tests.sh
	@sh scripts/check_imports.sh

test: kernel
	@sh tests/run_tests.sh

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
# The terminal UI: a separate crate, so ratatui never enters the runtime's dependency graph
# and the image stays without a TUI.
tui:
	cd tui && cargo build --release
	@printf 'built tui/target/release/orbitd-tui\n'

tui-test:
	cd tui && cargo test --release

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
# Small and dependency-light on purpose -- it forwards HTTP and decides nothing.
gateway:
	cd gateway && cargo build --release
	@printf 'built gateway/target/release/orbit-llm-gateway (%s bytes)\n' \
		"$$(wc -c < gateway/target/release/orbit-llm-gateway | tr -d ' ')"

gateway-musl:
	rustup target add $(MUSL_TARGET) >/dev/null
	cd gateway && CC_$(subst -,_,$(MUSL_TARGET))=musl-gcc \
		cargo build --release --target $(MUSL_TARGET)
	@printf 'built gateway/target/$(MUSL_TARGET)/release/orbit-llm-gateway (%s bytes, static)\n' \
		"$$(wc -c < gateway/target/$(MUSL_TARGET)/release/orbit-llm-gateway | tr -d ' ')"

gateway-test: gateway host
	@sh tests/gateway_tests.sh

# One session, credential outside the sandbox, hardened container. TASK=... WORKDIR=...
run-hardened: host-musl gateway-musl
	@IMAGE=$(IMAGE) WORKDIR=$(WORKDIR) TASK="$(TASK)" SESSION="$(SESSION)" \
		sh container/run.sh "$(TASK)"

# Run one task with the embedded runtime. WORKDIR is where the agent's commands run.
WORKDIR ?= $(CURDIR)
host-agent: host
	@ORBIT_AGENT_COMPONENT=$(abspath $(AGENT_COMPONENT)) ORBIT_WORKDIR=$(WORKDIR) \
		host/target/release/orbitd run $(if $(SESSION),--session $(SESSION)) "$(TASK)"

image: kernel host-musl gateway-musl
	$(PODMAN) build -t freeorbit:dev -f container/Containerfile .

clean:
	rm -rf $(DIST)
	cd kernel && $(MOON) clean
