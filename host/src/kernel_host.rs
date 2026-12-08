//! The embedding smoke test: the pure kernel component, called in-process.

use anyhow::Result;
use wasmtime::component::{Component, Linker};
use wasmtime::{Engine, Store};

wasmtime::component::bindgen!({
    path: "../kernel/wit",
    world: "orbit-kernel",
});

pub fn smoke(kernel: Option<String>) -> Result<()> {
    let kernel = kernel.unwrap_or_else(|| {
        format!("{}/../dist/orbit-kernel.component.wasm", env!("CARGO_MANIFEST_DIR"))
    });
    let engine = Engine::default();
    let component = Component::from_file(&engine, &kernel)
        .map_err(|e| anyhow::anyhow!("loading the kernel component at {kernel}: {e}"))?;
    let linker: Linker<()> = Linker::new(&engine);
    let mut store = Store::new(&engine, ());
    let api = OrbitKernel::instantiate(&mut store, &component, &linker)?;

    println!("version: {}", api.interface0.call_version(&mut store)?);
    let prompt = api.interface0.call_prompt(&mut store)?;
    println!("prompt: {} bytes", prompt.len());
    let reply = r#"{"action":"exec","shell":"ls -la","timeout_s":30}"#;
    println!("step: {}", api.interface0.call_step(&mut store, 1, 100, 1000, reply)?);
    Ok(())
}
