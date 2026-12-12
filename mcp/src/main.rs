//! `limes-mcp` — discover and call the external tools in the machine's MCP catalog.
//!
//! Phase 1: HTTP transport through the credential gateway. The model runs this inside the
//! sandbox; the credentials live in the gateway's environment (ADR 0003), so nothing here
//! reads, holds or prints a key.
//!
//!   limes-mcp list [--json]
//!   limes-mcp call <server> <tool> ['<json arguments>']

mod catalog;
mod client;
mod config;
mod jsonrpc;

use serde_json::{json, Value};
use std::env;
use std::process::exit;
use std::time::{SystemTime, UNIX_EPOCH};

const USAGE: &str = "\
limes-mcp — discover and call the external tools in this machine's MCP catalog

usage:
  limes-mcp list [--json]
  limes-mcp call <server> <tool> ['<json arguments>']

  list            print the servers and tools in $LIMES_MCP_CATALOG
  call            POST one JSON-RPC tools/call through the credential gateway

  No credential is needed here: each server's key lives in the gateway, which forwards the
  call. The gateway is reached on loopback at LIMES_GATEWAY_PORT (default 18990), or at the
  host:port of LIMES_API_BASE.

environment:
  LIMES_MCP_CATALOG      catalog path (default /mcp/catalog.json)
  LIMES_GATEWAY_PORT     gateway port on 127.0.0.1 (default 18990)
  LIMES_API_BASE         gateway base URL, used when LIMES_GATEWAY_PORT is unset
  LIMES_MCP_TIMEOUT_MS   call timeout in milliseconds (default 60000)";

/// One printable failure: a message for stderr and the exit status.
struct Failure {
    code: i32,
    message: String,
}

impl Failure {
    fn runtime(message: impl Into<String>) -> Self {
        Failure {
            code: 1,
            message: message.into(),
        }
    }

    fn usage(message: impl Into<String>) -> Self {
        Failure {
            code: 2,
            message: message.into(),
        }
    }
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if let Err(failure) = run(&args) {
        eprintln!("limes-mcp: {}", failure.message);
        if failure.code == 2 {
            eprintln!("\n{USAGE}");
        }
        exit(failure.code);
    }
}

/// The environment as the CLI sees it. A function pointer keeps the unit-testable pieces
/// in `config` free of process-global state.
fn lookup(name: &str) -> Option<String> {
    env::var(name).ok()
}

fn run(args: &[String]) -> Result<(), Failure> {
    match args.first().map(String::as_str) {
        Some("list") => list(&args[1..]),
        Some("call") => call(&args[1..]),
        Some("--help" | "-h") => {
            println!("{USAGE}");
            Ok(())
        }
        Some("--version" | "-V") => {
            println!("limes-mcp {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Some(other) => Err(Failure::usage(format!("unknown command {other:?}"))),
        None => Err(Failure::usage("no command given")),
    }
}

fn list(args: &[String]) -> Result<(), Failure> {
    let mut json_mode = false;
    for arg in args {
        match arg.as_str() {
            "--json" => json_mode = true,
            other => return Err(Failure::usage(format!("list does not take {other:?}"))),
        }
    }
    let path = config::catalog_path(&lookup);
    let catalog = catalog::load(&path).map_err(|error| Failure::runtime(error.to_string()))?;
    if json_mode {
        let text = serde_json::to_string_pretty(&catalog)
            .map_err(|error| Failure::runtime(format!("cannot encode the catalog: {error}")))?;
        println!("{text}");
        return Ok(());
    }
    if catalog.servers.is_empty() {
        println!("no MCP servers in {path}");
        return Ok(());
    }
    for server in &catalog.servers {
        if server.url.is_empty() {
            println!("{}", server.name);
        } else {
            println!("{}  {}", server.name, server.url);
        }
        for tool in &server.tools {
            if tool.description.is_empty() {
                println!("  {}", tool.name);
            } else {
                println!("  {}  {}", tool.name, tool.description);
            }
        }
    }
    Ok(())
}

fn call(args: &[String]) -> Result<(), Failure> {
    let (server, tool, raw_arguments) = match args {
        [server, tool] => (server.as_str(), tool.as_str(), None),
        [server, tool, arguments] => (server.as_str(), tool.as_str(), Some(arguments.as_str())),
        _ => {
            return Err(Failure::usage(
                "call needs <server> <tool> and optionally one JSON arguments object",
            ))
        }
    };
    // A JSON object argument is optional; no arguments is the empty object, which is what
    // most tools expect for a probe.
    let arguments: Value = match raw_arguments {
        Some(raw) => serde_json::from_str(raw).map_err(|error| {
            Failure::usage(format!("tool arguments are not valid JSON: {error}"))
        })?,
        None => json!({}),
    };
    for (label, name) in [("server", server), ("tool", tool)] {
        if !client::is_path_safe(name) {
            return Err(Failure::usage(format!(
                "{label} name {name:?} is not URL-safe (use letters, digits, '.', '_', '-')"
            )));
        }
    }

    // Discover first: the catalog is cheap and mounted here, so an unknown name is a clear
    // local error instead of a gateway 404 that says less.
    let path = config::catalog_path(&lookup);
    let catalog = catalog::load(&path).map_err(|error| Failure::runtime(error.to_string()))?;
    catalog
        .validate(server, tool)
        .map_err(Failure::runtime)?;
    warn_if_credentials_are_here(server);

    let timeout_ms = config::timeout_ms(&lookup).map_err(Failure::runtime)?;
    let addr = config::gateway_addr(&lookup).map_err(Failure::runtime)?;
    let body = jsonrpc::call_body(request_id(), tool, &arguments).map_err(Failure::runtime)?;

    let response = client::call(&addr, timeout_ms, server, tool, &body).map_err(Failure::runtime)?;
    // The upstream response is the output, byte for byte; a missing trailing newline is
    // added so a terminal does not glue the next prompt to it.
    print!("{response}");
    if !response.ends_with('\n') {
        println!();
    }
    Ok(())
}

/// A per-invocation JSON-RPC id: milliseconds since the epoch. Unique enough for one
/// request/response over a loopback connection, and readable in a mock provider's log.
fn request_id() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(1)
        .max(1)
}

/// If a server's credential is visible in this process's environment, the deployment put it
/// in the sandbox -- the one thing the gateway arrangement exists to prevent. Say so, and
/// only the variable name: a warning that printed the value would be the leak itself.
/// This is a warning, not a failure: the call still needs no credential and still works.
fn warn_if_credentials_are_here(server: &str) {
    for name in [config::key_var(server), config::key_file_var(server)] {
        let present = lookup(&name)
            .map(|value| !value.trim().is_empty())
            .unwrap_or(false);
        if present {
            eprintln!(
                "limes-mcp: warning: {name} is set in this process's environment; MCP \
                 credentials belong to the gateway, not the sandbox"
            );
        }
    }
}
