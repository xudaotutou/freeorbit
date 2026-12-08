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
    settings: Settings,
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
        let body = format!(
            r#"{{"model":{},"messages":{}}}"#,
            serde_quote(&model),
            messages
        );
        // Transport is the host's job; the guest never sees a socket.
        let out = Command::new("curl")
            .args(["-sS", "--max-time", "300", "-X", "POST"])
            .arg(format!("{base}/chat/completions"))
            .args(["-H", &format!("Authorization: Bearer {key}")])
            .args(["-H", "content-type: application/json"])
            .args(["-d", &body])
            .output()
            .map_err(|e| e.to_string())?;
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        match extract_content(&text) {
            Some(c) => Ok(c),
            None => Err(format!(
                "the model response had no content: {}",
                &text.chars().take(300).collect::<String>()
            )),
        }
    }
}

impl bindings::freeorbit::agent::config::Host for HostState {
    fn current(&mut self) -> Settings {
        self.settings.clone()
    }
}

fn serde_quote(s: &str) -> String {
    let escaped = s.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{escaped}\"")
}

/// Pull `.choices[0].message.content` out of a chat-completions response without a JSON
/// dependency: the field is the last `"content":"..."` in practice, and a miss is reported.
fn extract_content(resp: &str) -> Option<String> {
    let marker = "\"content\":";
    let idx = resp.rfind(marker)? + marker.len();
    let rest = resp[idx..].trim_start();
    if !rest.starts_with('"') {
        return None;
    }
    let mut out = String::new();
    let mut chars = rest[1..].chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Some(out),
            '\\' => match chars.next()? {
                'n' => out.push('\n'),
                't' => out.push('\t'),
                'r' => out.push('\r'),
                'u' => {
                    let hex: String = chars.by_ref().take(4).collect();
                    if let Ok(code) = u32::from_str_radix(&hex, 16) {
                        if let Some(ch) = char::from_u32(code) {
                            out.push(ch);
                        }
                    }
                }
                other => out.push(other),
            },
            other => out.push(other),
        }
    }
    None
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
        settings: Settings {
            max_turns: std::env::var("ORBIT_MAX_TURNS").ok().and_then(|v| v.parse().ok()).unwrap_or(40),
            context_limit: std::env::var("ORBIT_CTX_LIMIT").ok().and_then(|v| v.parse().ok()).unwrap_or(128_000),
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
