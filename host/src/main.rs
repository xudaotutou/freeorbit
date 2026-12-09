//! orbitd — the FreeOrbit host.
//!
//! Two runtimes live here:
//! * `smoke` loads the pure kernel component and calls its typed interface (embedding).
//! * `run`   loads the agent component, serves its `executor` / `memory` / `llm` /
//!   `config` imports, and lets the guest own the whole loop (ADR 0002).
//!
//! The host provides capabilities only. It does not decide how to solve the task, what
//! to remember, or how long a command may run.

use std::path::PathBuf;

mod agent_host;
mod kernel_host;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let mode = args.next().unwrap_or_else(|| "smoke".to_string());
    match mode.as_str() {
        "smoke" => kernel_host::smoke(args.next()),
        "run" => {
            // One task is one session; several tasks are several sessions driven
            // concurrently by this one process.
            let tasks: Vec<String> = args.collect();
            if tasks.is_empty() || tasks.join("").trim().is_empty() {
                anyhow::bail!("usage: orbitd run <task> [<task>...]");
            }
            agent_host::run_tasks(tasks).await
        }
        "version" => {
            println!("orbitd {} (embedded wasmtime host)", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        other => anyhow::bail!("unknown mode {other}: expected smoke, run or version"),
    }
}

/// Where a session keeps its state; `ORBIT_SESSION` or `./.orbit/session`.
pub fn session_dir() -> PathBuf {
    std::env::var_os("ORBIT_SESSION")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(".orbit/session"))
}
