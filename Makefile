MOON ?= moon
WASMTOOLS ?= wasm-tools
WITBINDGEN ?= wit-bindgen
PODMAN ?= podman
DIST := dist
CORE := $(DIST)/orbit-kernel.core.wasm
COMPONENT := $(DIST)/orbit-kernel.component.wasm
GEN_WASM := kernel/_build/wasm/release/build/gen/gen.wasm
WIT := kernel/wit

.PHONY: all kernel bindings test check-imports clean image host host-run

all: kernel

# The kernel is a MoonBit WebAssembly component: wit-bindgen supplies the ABI, the
# compiler emits core wasm, and wasm-tools turns it into a component whose typed
# interface wasmtime can call without a custom host.
kernel:
	cd kernel && $(MOON) build --target wasm --release
	@mkdir -p $(DIST)
	$(WASMTOOLS) component embed $(WIT) $(GEN_WASM) --encoding utf16 --output $(CORE)
	$(WASMTOOLS) component new $(CORE) --output $(COMPONENT)
	@printf 'built %s (%s bytes)\n' "$(COMPONENT)" "$$(wc -c < $(COMPONENT) | tr -d ' ')"

# Regenerate the typed bindings after editing kernel/wit/world.wit.
bindings:
	cd kernel && $(WITBINDGEN) moonbit wit/world.wit --out-dir . \
		--ignore-module-file --project-name freeorbit/kernel
	@sh scripts/gen-abi-shim.sh

test: kernel
	@sh tests/run_tests.sh

check-imports: kernel
	@sh scripts/check_imports.sh

# The embedded Rust host (ADR 0002): loads the same component in-process and calls its
# typed interface, with no wasmtime CLI and no wave encoding in between.
host: kernel
	cd host && cargo build --release

host-run: host
	cd host && ./target/release/orbitd ../$(COMPONENT)

image: kernel
	$(PODMAN) build -t freeorbit:dev -f container/Containerfile .

clean:
	rm -rf $(DIST)
	cd kernel && $(MOON) clean
