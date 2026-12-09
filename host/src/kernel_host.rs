//! The kernel test fixture: a tiny component that exports only the protocol.
//!
//! It is not part of a deployment. It exists so the protocol can be exercised without a
//! host, and so the project keeps a working example of "MoonBit produces a component with
//! no imports" (ADR 0001).

use anyhow::{anyhow, Result};
use wasmtime::component::{Component, Linker};
use wasmtime::{Config, Engine, Store};

mod bindings {
    wasmtime::component::bindgen!({
        path: "../kernel/wit",
        world: "orbit-kernel",
    });
}

fn fixture_path() -> std::path::PathBuf {
    std::env::var_os("ORBIT_KERNEL")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            std::path::PathBuf::from(format!(
                "{}/../tests/fixtures/orbit-kernel.component.wasm",
                env!("CARGO_MANIFEST_DIR")
            ))
        })
}

fn err<E: std::fmt::Display>(e: E) -> anyhow::Error {
    anyhow!("{e}")
}

/// `orbitd kernel <prompt|version|step ...>`
pub fn dispatch(args: &[String]) -> Result<()> {
    let sub = args
        .first()
        .ok_or_else(|| anyhow!("kernel needs prompt, version or step"))?;
    match sub.as_str() {
        "prompt" => {
            let out = call(|store, api| api.call_prompt(store).map_err(err))?;
            println!("{out}");
            Ok(())
        }
        "version" => {
            let out = call(|store, api| api.call_version(store).map_err(err))?;
            println!("{out}");
            Ok(())
        }
        "step" => {
            let rest = &args[1..];
            if rest.len() < 4 {
                return Err(anyhow!("kernel step <turn> <ctx-tokens> <ctx-limit> <reply>"));
            }
            let turn: u32 = rest[0].parse()?;
            let ctx: u32 = rest[1].parse()?;
            let limit: u32 = rest[2].parse()?;
            let reply = rest[3..].join(" ");
            let out = call(|store, api| {
                api.call_step(store, turn, ctx, limit, &reply).map_err(err)
            })?;
            println!("{out}");
            Ok(())
        }
        other => Err(anyhow!("unknown kernel command {other}")),
    }
}

fn call<T>(
    f: impl FnOnce(&mut Store<()>, &bindings::exports::freeorbit::kernel::api::Guest) -> Result<T>,
) -> Result<T> {
    let mut config = Config::new();
    config.wasm_component_model(true);
    let engine = Engine::new(&config).map_err(err)?;
    let component =
        Component::from_file(&engine, fixture_path()).map_err(|e| anyhow!("loading the kernel fixture: {e}"))?;
    let linker: Linker<()> = Linker::new(&engine);
    let mut store = Store::new(&engine, ());
    let world = bindings::OrbitKernel::instantiate(&mut store, &component, &linker)
        .map_err(|e| anyhow!("instantiating the kernel fixture: {e}"))?;
    f(&mut store, world.freeorbit_kernel_api())
}
