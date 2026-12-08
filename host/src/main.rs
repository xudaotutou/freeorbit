//! orbitd — the embedded FreeOrbit host.
//!
//! For now it proves the embedding: it loads the kernel component, instantiates it with
//! stock WASI only, and calls the typed interface. The executor/memory/llm imports and a
//! warm per-session loop are ADR 0002's next step.

use anyhow::Result;
use wasmtime::component::{Component, Linker};
use wasmtime::error::Context as _;
use wasmtime::{Engine, Store};

wasmtime::component::bindgen!({
    path: "../kernel/wit",
    world: "orbit-kernel",
});

fn main() -> Result<()> {
    let kernel = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "../dist/orbit-kernel.component.wasm".to_string());
    let engine = Engine::default();
    let component = Component::from_file(&engine, &kernel)
        .with_context(|| format!("loading the kernel component at {kernel}"))?;
    let linker: Linker<()> = Linker::new(&engine);
    let mut store = Store::new(&engine, ());
    let api = OrbitKernel::instantiate(&mut store, &component, &linker)?;

    println!("version: {}", api.interface0.call_version(&mut store)?);
    let prompt = api.interface0.call_prompt(&mut store)?;
    println!("prompt: {} bytes", prompt.len());

    let reply = r#"{"action":"exec","shell":"ls -la","timeout_s":30}"#;
    let action = api.interface0.call_step(&mut store, 1, 100, 1000, reply)?;
    println!("step: {action}");

    let rejected = api.interface0.call_step(&mut store, 2, 10, 1000, "Sure, I will run ls.")?;
    println!("rejected: {rejected}");
    Ok(())
}
