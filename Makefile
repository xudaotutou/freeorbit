MOON ?= moon
WASMTOOLS ?= wasm-tools
PODMAN ?= podman
DIST := dist
KERNEL := kernel/_build/wasm/release/build/src/src.wasm

.PHONY: all kernel test check-imports clean image

all: kernel

kernel:
	cd kernel && $(MOON) build --target wasm --release
	@mkdir -p $(DIST)
	@cp $(KERNEL) $(DIST)/orbit-kernel.wasm
	@printf 'built %s/orbit-kernel.wasm (%s bytes)\n' "$(DIST)" "$$(wc -c < $(DIST)/orbit-kernel.wasm | tr -d ' ')"

# The kernel may import standard WASI only. A custom host import would mean the design
# has drifted: stock wasmtime cannot serve it, so catch it here rather than at runtime.
check-imports: kernel
	@sh scripts/check_imports.sh

test: kernel
	@sh tests/run_tests.sh

image: kernel
	$(PODMAN) build -t freeorbit:dev -f container/Containerfile .

clean:
	rm -rf $(DIST)
	cd kernel && $(MOON) clean
