//! Serving the agent component's imports, then letting the guest loop.
//!
//! The four imports are the only things the host does: run a shell command, persist the
//! transcript, make one model call, and report the bounded settings. Every decision
//! inside the loop belongs to the guest.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::Result;
use wasmtime::component::{Component, HasSelf, Linker};
use wasmtime::{Engine, Store};

mod bindings {
    wasmtime::component::bindgen!({
        path: "../kernel/wit-agent",
        world: "orbit-agent",
    });
}

use bindings::freeorbit::agent::config::Settings;
use bindings::freeorbit::agent::executor::ExecResult;

pub struct HostState {
    session: PathBuf,
    workdir: PathBuf,
    mock: Option<Vec<String>>,
    mock_turn: usize,
    /// Usage scripted for mock runs: (input, output, cached) tokens per turn.
    mock_usage: Option<(u64, u64, u64)>,
    settings: Settings,
    usage: bindings::freeorbit::agent::meter::Usage,
}

/// USD per 1M tokens. In micro-dollars a token costs exactly the per-million price, which
/// keeps the meter integer-only and explains the multiplication below.
fn price(name: &str, default: f64) -> f64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn charge(usage: &mut bindings::freeorbit::agent::meter::Usage, input: u64, output: u64, cached: u64) {
    let price_in = price("ORBIT_PRICE_IN", 0.0);
    let price_out = price("ORBIT_PRICE_OUT", 0.0);
    let price_cached = price("ORBIT_PRICE_CACHED", price_in);
    let micros = (input.saturating_sub(cached)) as f64 * price_in
        + cached as f64 * price_cached
        + output as f64 * price_out;
    usage.input_tokens = usage.input_tokens.saturating_add(input);
    usage.output_tokens = usage.output_tokens.saturating_add(output);
    usage.cached_tokens = usage.cached_tokens.saturating_add(cached);
    usage.cost_micros = usage.cost_micros.saturating_add(micros.round() as u64);
}

fn messages_path(session: &Path) -> PathBuf {
    session.join("transcript.json")
}

/// Run `bash -lc` with a deadline, the same primitive the shell driver uses. `timeout(1)`
/// keeps this dependency-free while still killing the whole command at the deadline.
fn run_shell(workdir: &Path, shell: &str, timeout_s: u32) -> Result<(u32, String)> {
    let out = Command::new("timeout")
        .arg(format!("{timeout_s}s"))
        .arg("bash")
        .arg("-lc")
        .arg(shell)
        .current_dir(workdir)
        .output()
        .map_err(|e| anyhow::anyhow!("spawning the command: {e}"))?;
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    let code = out.status.code().unwrap_or(124) as u32;
    if code == 124 {
        text.push_str(&format!("\n[killed after {timeout_s}s timeout]"));
    }
    Ok((code, text))
}

fn mock_reply(line: &str) -> String {
    // A mock reply is the model's raw text: JSON escapes inside it stay JSON escapes.
    line.trim_end_matches('\\').to_string()
}

impl bindings::freeorbit::agent::executor::Host for HostState {
    fn execute(&mut self, shell: String, timeout_s: u32) -> Result<ExecResult, String> {
        let log_dir = self.session.join("log");
        fs::create_dir_all(&log_dir).map_err(|e| e.to_string())?;
        let (code, output) = run_shell(&self.workdir, &shell, timeout_s).map_err(|e| e.to_string())?;
        if let Ok(mut f) = fs::File::create(log_dir.join("last-command.txt")) {
            let _ = writeln!(f, "$ {shell}\n{output}");
        }
        Ok(ExecResult { exit_code: code, output })
    }
}

impl bindings::freeorbit::agent::memory::Host for HostState {
    fn read(&mut self) -> String {
        let p = messages_path(&self.session);
        if !p.exists() {
            return String::new();
        }
        fs::read_to_string(p).unwrap_or_default()
    }

    fn write(&mut self, transcript: String) -> Result<(), String> {
        fs::create_dir_all(&self.session).map_err(|e| e.to_string())?;
        let p = messages_path(&self.session);
        let tmp = p.with_extension("json.tmp");
        fs::write(&tmp, transcript).map_err(|e| e.to_string())?;
        fs::rename(&tmp, &p).map_err(|e| e.to_string())?;
        Ok(())
    }
}

impl bindings::freeorbit::agent::llm::Host for HostState {
    fn complete(&mut self, messages: String) -> Result<String, String> {
        if let Some(lines) = &self.mock {
            if self.mock_turn < lines.len() {
                let line = lines[self.mock_turn].clone();
                self.mock_turn += 1;
                if let Some((input, output, cached)) = self.mock_usage {
                    charge(&mut self.usage, input, output, cached);
                }
                return Ok(mock_reply(&line));
            }
            return Err("the mock script ran out of replies".to_string());
        }
        let key = match std::env::var("ORBIT_API_KEY") {
            Ok(k) if !k.is_empty() => k,
            _ => return Err("ORBIT_API_KEY is not set".to_string()),
        };
        let base = std::env::var("ORBIT_API_BASE")
            .unwrap_or_else(|_| "https://api.openai.com/v1".to_string());
        let model = std::env::var("ORBIT_MODEL").unwrap_or_else(|_| "gpt-4o-mini".to_string());

        // `messages` arrives as a JSON array from the guest; splice it in as-is.
        let body = format!(
            r#"{{"model":{},"messages":{}}}"#,
            serde_json::to_string(&model).map_err(|e| e.to_string())?,
            messages
        );
        // The host enforces the ceiling; the guest decides everything else.
        if self.settings.max_cost_micros > 0
            && self.usage.cost_micros >= self.settings.max_cost_micros
        {
            return Err(format!(
                "stopped: spend {} micros reached the budget {}",
                self.usage.cost_micros, self.settings.max_cost_micros
            ));
        }
        let response = ureq::post(&format!("{base}/chat/completions"))
            .set("Authorization", &format!("Bearer {key}"))
            .set("content-type", "application/json")
            .timeout(std::time::Duration::from_secs(300))
            .send_string(&body);
        let text = match response {
            Ok(r) => r.into_string().map_err(|e| e.to_string())?,
            Err(ureq::Error::Status(code, r)) => {
                let detail = r.into_string().unwrap_or_default();
                return Err(format!("HTTP {code}: {}", &detail.chars().take(500).collect::<String>()));
            }
            Err(e) => return Err(e.to_string()),
        };
        let parsed: serde_json::Value = serde_json::from_str(&text)
            .map_err(|e| format!("the model response was not JSON: {e}"))?;
        // Real usage when the provider reports it: this is the meter the guest reads.
        let input = parsed["usage"]["prompt_tokens"].as_u64();
        let output = parsed["usage"]["completion_tokens"].as_u64();
        let cached = parsed["usage"]["prompt_tokens_details"]["cached_tokens"].as_u64();
        if input.is_some() || output.is_some() {
            charge(&mut self.usage, input.unwrap_or(0), output.unwrap_or(0), cached.unwrap_or(0));
        }
        match parsed["choices"][0]["message"]["content"].as_str() {
            Some(content) => Ok(content.to_string()),
            None => Err(format!(
                "the model response had no content: {}",
                &text.chars().take(300).collect::<String>()
            )),
        }
    }
}

impl bindings::freeorbit::agent::meter::Host for HostState {
    fn current(&mut self) -> bindings::freeorbit::agent::meter::Usage {
        self.usage.clone()
    }
}

impl bindings::freeorbit::agent::config::Host for HostState {
    fn current(&mut self) -> Settings {
        self.settings.clone()
    }
}



fn load_mock() -> Option<Vec<String>> {
    let path = std::env::var_os("ORBIT_MOCK")?;
    let text = fs::read_to_string(path).ok()?;
    Some(text.lines().map(|l| l.to_string()).filter(|l| !l.is_empty()).collect())
}

pub fn run(task: &str) -> Result<()> {
    let session = super::session_dir();
    fs::create_dir_all(&session)?;
    let workdir = PathBuf::from(
        std::env::var("ORBIT_WORKDIR").unwrap_or_else(|_| ".".to_string()),
    );
    let state = HostState {
        session,
        workdir,
        mock: load_mock(),
        mock_turn: 0,
        mock_usage: std::env::var("ORBIT_MOCK_USAGE").ok().and_then(|v| {
            let parts: Vec<u64> = v.split(',').filter_map(|p| p.trim().parse().ok()).collect();
            if parts.len() == 3 { Some((parts[0], parts[1], parts[2])) } else { None }
        }),
        settings: Settings {
            max_turns: std::env::var("ORBIT_MAX_TURNS").ok().and_then(|v| v.parse().ok()).unwrap_or(40),
            context_limit: std::env::var("ORBIT_CTX_LIMIT").ok().and_then(|v| v.parse().ok()).unwrap_or(128_000),
            max_cost_micros: std::env::var("ORBIT_MAX_COST")
                .ok()
                .and_then(|v| v.parse::<f64>().ok())
                .map(|usd| (usd * 1_000_000.0).round() as u64)
                .unwrap_or(0),
        },
        usage: bindings::freeorbit::agent::meter::Usage {
            input_tokens: 0,
            output_tokens: 0,
            cached_tokens: 0,
            cost_micros: 0,
        },
    };

    // Resolved next to the crate when run from a checkout; ORBIT_AGENT_COMPONENT wins
    // wherever it is installed.
    let kernel = std::env::var("ORBIT_AGENT_COMPONENT").unwrap_or_else(|_| {
        format!("{}/../dist/orbit-agent.component.wasm", env!("CARGO_MANIFEST_DIR"))
    });
    let engine = Engine::default();
    let component = Component::from_file(&engine, &kernel)
        .map_err(|e| anyhow::anyhow!("loading the agent component at {kernel}: {e}"))?;
    let mut linker: Linker<HostState> = Linker::new(&engine);
    bindings::OrbitAgent::add_to_linker::<_, HasSelf<_>>(&mut linker, |s: &mut HostState| s)?;

    let mut store = Store::new(&engine, state);
    let api = bindings::OrbitAgent::instantiate(&mut store, &component, &linker)?;
    let result = api.freeorbit_agent_agent().call_run(&mut store, task)?;
    match result {
        Ok(summary) => {
            println!("{summary}");
            Ok(())
        }
        Err(reason) => {
            anyhow::bail!("the agent failed: {reason}")
        }
    }
}
