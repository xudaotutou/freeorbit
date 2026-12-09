//! Serving the agent component's imports, then letting the guest loop.
//!
//! `execute` and `complete` are `async func` in WIT, so they are served with
//! `HostWithStore`/concurrent host functions: while a command or a model call is in
//! flight, the host can drive other sessions instead of parking a thread. `memory`,
//! `config` and `meter` stay synchronous — they are file/整 arithmetic and never wait.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{anyhow, Result};
use tokio::process::Command;
use wasmtime::component::{Accessor, Component, HasSelf, Linker};
use wasmtime::{Config, Engine, Store};

mod bindings {
    wasmtime::component::bindgen!({
        path: "../kernel/wit-agent",
        world: "orbit-agent",
    });
}

use bindings::freeorbit::agent::config::Settings;
use bindings::freeorbit::agent::executor::ExecResult;
use bindings::freeorbit::agent::meter::Usage;

pub struct HostState {
    session: PathBuf,
    session_id: String,
    task: String,
    turns: u64,
    workdir: PathBuf,
    mock: Option<Vec<String>>,
    mock_turn: usize,
    /// Usage scripted for mock runs: (input, output, cached) tokens per turn.
    mock_usage: Option<(u64, u64, u64)>,
    settings: Settings,
    usage: Usage,
}

fn messages_path(session: &Path) -> PathBuf {
    session.join("transcript.json")
}

/// USD per 1M tokens. In micro-dollars a token costs exactly the per-million price, so the
/// meter stays integer-only.
fn price(name: &str, default: f64) -> f64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// Write the session's meta.json from the state, so `orbitd sessions` sees real progress.
fn persist_meta(state: &HostState, status: &str, summary: Option<&str>) {
    let meta = crate::sessions::Meta {
        session: state.session_id.clone(),
        task: state.task.clone(),
        turns: state.turns,
        in_tokens: state.usage.input_tokens,
        out_tokens: state.usage.output_tokens,
        cost_usd: state.usage.cost_micros as f64 / 1_000_000.0,
        status: status.to_string(),
        summary: summary.map(|s| s.to_string()),
        started: crate::sessions::now_iso(),
    };
    if let Err(e) = meta.write(&state.session) {
        eprintln!("orbitd: could not write meta.json: {e}");
    }
}

fn charge(usage: &mut Usage, input: u64, output: u64, cached: u64) {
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

/// Send a signal to the command's whole process group.
///
/// A negative pid addresses the group; the command was spawned with `process_group(0)`, so
/// its group id is its own pid. `ESRCH` simply means nothing is left to signal.
#[cfg(unix)]
fn signal_group(pgid: i32, signal: i32) {
    unsafe {
        libc::kill(-pgid, signal);
    }
}

/// Read a pipe to the end, but never block forever: a process that escaped the group can
/// hold the write end open after the deadline, and the timeout message must still return.
async fn drain(mut task: tokio::task::JoinHandle<Vec<u8>>) -> Vec<u8> {
    tokio::select! {
        result = &mut task => result.unwrap_or_default(),
        _ = tokio::time::sleep(std::time::Duration::from_secs(2)) => {
            task.abort();
            Vec::new()
        }
    }
}

async fn read_pipe(mut reader: impl tokio::io::AsyncRead + Unpin) -> Vec<u8> {
    use tokio::io::AsyncReadExt;
    let mut buf = Vec::new();
    let _ = reader.read_to_end(&mut buf).await;
    buf
}

/// `bash -lc` in its own process group, with a deadline.
///
/// The deadline kills the *group*, not just the child: a command like `make -j` spawns a
/// tree, and killing only the shell would leave the tree running after the model was told
/// the command was stopped. SIGTERM gets a short grace period so a command can clean up,
/// then SIGKILL finishes the job.
async fn run_shell(workdir: &Path, shell: &str, timeout_s: u32) -> Result<(u32, String)> {
    let mut command = Command::new("bash");
    command
        .arg("-lc")
        .arg(shell)
        .current_dir(workdir)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    let mut child = command
        .spawn()
        .map_err(|e| anyhow!("spawning the command: {e}"))?;
    let pgid = child.id().map(|id| id as i32);

    let stdout = child.stdout.take().expect("stdout is piped");
    let stderr = child.stderr.take().expect("stderr is piped");
    let out_task = tokio::spawn(read_pipe(stdout));
    let err_task = tokio::spawn(read_pipe(stderr));

    let deadline = Duration::from_secs(timeout_s.max(1) as u64);
    let mut killed = false;
    let status = match tokio::time::timeout(deadline, child.wait()).await {
        Ok(Ok(status)) => Some(status),
        Ok(Err(e)) => return Err(anyhow!("the command failed to run: {e}")),
        Err(_) => {
            if let Some(pgid) = pgid {
                signal_group(pgid, libc::SIGTERM);
                tokio::time::sleep(Duration::from_millis(250)).await;
                signal_group(pgid, libc::SIGKILL);
            }
            // Reap the child ourselves so it cannot become a zombie we own.
            let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
            killed = true;
            None
        }
    };

    let mut text = String::from_utf8_lossy(&drain(out_task).await).into_owned();
    text.push_str(&String::from_utf8_lossy(&drain(err_task).await));
    match status {
        Some(status) => Ok((status.code().unwrap_or(124) as u32, text)),
        None if killed => Ok((124, format!("[killed after {timeout_s}s timeout]"))),
        None => Ok((124, text)),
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

impl bindings::freeorbit::agent::config::Host for HostState {
    fn current(&mut self) -> Settings {
        self.settings.clone()
    }
}

impl bindings::freeorbit::agent::meter::Host for HostState {
    fn current(&mut self) -> Usage {
        self.usage.clone()
    }
}

// The async interfaces still have a marker `Host` trait that the projection (`HasSelf`)
// must satisfy; the real work is in `HostWithStore` below.
impl bindings::freeorbit::agent::executor::Host for HostState {}
impl bindings::freeorbit::agent::llm::Host for HostState {}

// ---- asynchronous imports ------------------------------------------------------------

impl bindings::freeorbit::agent::executor::HostWithStore<HostState> for HasSelf<HostState> {
    fn execute(
        accessor: &Accessor<HostState, Self>,
        shell: String,
        timeout_s: u32,
    ) -> impl std::future::Future<Output = Result<ExecResult, String>> + Send {
        let (workdir, session) = accessor.with(|mut access| {
            let state = access.data_mut();
            (state.workdir.clone(), state.session.clone())
        });
        async move {
            let log_dir = session.join("log");
            let _ = fs::create_dir_all(&log_dir);
            let (code, output) = run_shell(&workdir, &shell, timeout_s)
                .await
                .map_err(|e| e.to_string())?;
            if let Ok(mut f) = fs::File::create(log_dir.join("last-command.txt")) {
                use std::io::Write;
                let _ = writeln!(f, "$ {shell}\n{output}");
            }
            Ok(ExecResult { exit_code: code, output })
        }
    }

    /// Several commands at once: spawned together, results reassembled in input order.
    fn execute_many(
        accessor: &Accessor<HostState, Self>,
        commands: Vec<bindings::freeorbit::agent::executor::Command>,
    ) -> impl std::future::Future<Output = Vec<Result<ExecResult, String>>> + Send {
        let (workdir, session) = accessor.with(|mut access| {
            let state = access.data_mut();
            (state.workdir.clone(), state.session.clone())
        });
        async move {
            let n = commands.len();
            let mut set = tokio::task::JoinSet::new();
            for (i, command) in commands.into_iter().enumerate() {
                let workdir = workdir.clone();
                set.spawn(async move {
                    let result = run_shell(&workdir, &command.shell, command.timeout_s)
                        .await
                        .map(|(code, output)| ExecResult { exit_code: code, output })
                        .map_err(|e| e.to_string());
                    (i, command.shell, result)
                });
            }
            let mut slots: Vec<Option<Result<ExecResult, String>>> = (0..n).map(|_| None).collect();
            let mut log = String::new();
            while let Some(joined) = set.join_next().await {
                match joined {
                    Ok((i, shell, result)) => {
                        if let Ok(res) = &result {
                            log.push_str(&format!("$ {shell}\n{}\n", res.output));
                        }
                        slots[i] = Some(result);
                    }
                    Err(e) => {
                        log.push_str(&format!("[harness] a command task failed: {e}\n"));
                    }
                }
            }
            let log_dir = session.join("log");
            let _ = fs::create_dir_all(&log_dir);
            if let Ok(mut f) = fs::File::create(log_dir.join("last-batch.txt")) {
                use std::io::Write;
                let _ = f.write_all(log.as_bytes());
            }
            slots
                .into_iter()
                .map(|slot| slot.unwrap_or_else(|| Err("the command task failed".to_string())))
                .collect()
        }
    }
}

impl bindings::freeorbit::agent::llm::HostWithStore<HostState> for HasSelf<HostState> {
    fn complete(
        accessor: &Accessor<HostState, Self>,
        messages: String,
    ) -> impl std::future::Future<Output = Result<String, String>> + Send {
        // Take what this call needs, and advance the mock script before awaiting.
        let (mock_line, mock_usage, max_cost, spent) = accessor.with(|mut access| {
            let state = access.data_mut();
            let line = match &state.mock {
                Some(lines) if state.mock_turn < lines.len() => Some(lines[state.mock_turn].clone()),
                _ => None,
            };
            (line, state.mock_usage, state.settings.max_cost_micros, state.usage.cost_micros)
        });
        async move {
            // The host enforces the ceiling; the guest decides everything else.
            if max_cost > 0 && spent >= max_cost {
                return Err(format!(
                    "stopped: spend {spent} micros reached the budget {max_cost}"
                ));
            }
            if let Some(line) = mock_line {
                let reply = mock_reply(&line);
                accessor.with(|mut access| {
                    let state = access.data_mut();
                    state.mock_turn += 1;
                    state.turns += 1;
                    match mock_usage {
                        Some((i, o, c)) => charge(&mut state.usage, i, o, c),
                        // No scripted usage: estimate, so a ceiling still means something.
                        None => charge(
                            &mut state.usage,
                            messages.len() as u64 / 4,
                            reply.len() as u64 / 4,
                            0,
                        ),
                    }
                    persist_meta(state, "running", None);
                });
                return Ok(reply);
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
                serde_json::to_string(&model).map_err(|e| e.to_string())?,
                messages
            );
            let text = match ureq::post(&format!("{base}/chat/completions"))
                .set("Authorization", &format!("Bearer {key}"))
                .set("content-type", "application/json")
                .timeout(std::time::Duration::from_secs(300))
                .send_string(&body)
            {
                Ok(r) => r.into_string().map_err(|e| e.to_string())?,
                Err(ureq::Error::Status(code, r)) => {
                    let detail = r.into_string().unwrap_or_default();
                    return Err(format!(
                        "HTTP {code}: {}",
                        &detail.chars().take(500).collect::<String>()
                    ));
                }
                Err(e) => return Err(e.to_string()),
            };
            let parsed: serde_json::Value = serde_json::from_str(&text)
                .map_err(|e| format!("the model response was not JSON: {e}"))?;
            let content = parsed["choices"][0]["message"]["content"]
                .as_str()
                .ok_or_else(|| {
                    format!(
                        "the model response had no content: {}",
                        &text.chars().take(300).collect::<String>()
                    )
                })?
                .to_string();
            let input = parsed["usage"]["prompt_tokens"].as_u64().unwrap_or(0);
            let output = parsed["usage"]["completion_tokens"].as_u64().unwrap_or(0);
            let cached = parsed["usage"]["prompt_tokens_details"]["cached_tokens"]
                .as_u64()
                .unwrap_or(0);
            accessor.with(|mut access| {
                let state = access.data_mut();
                state.turns += 1;
                if parsed["usage"].is_object() {
                    charge(&mut state.usage, input, output, cached);
                } else {
                    // A provider (or proxy) that omits usage must not make the ceiling
                    // unenforceable: estimate at the conventional 4 bytes per token.
                    let (in_est, out_est) = (messages.len() as u64 / 4, content.len() as u64 / 4);
                    charge(&mut state.usage, in_est, out_est, 0);
                }
                persist_meta(state, "running", None);
            });
            Ok(content)
        }
    }
}

// ---- run ------------------------------------------------------------------------------

fn mock_reply(line: &str) -> String {
    // A mock reply is the model's raw text: JSON escapes inside it stay JSON escapes.
    line.trim_end_matches('\\').to_string()
}

fn load_mock() -> Option<Vec<String>> {
    let path = std::env::var_os("ORBIT_MOCK")?;
    let text = fs::read_to_string(path).ok()?;
    Some(
        text.lines()
            .map(|l| l.to_string())
            .filter(|l| !l.is_empty())
            .collect(),
    )
}

fn state_for(session: PathBuf, session_id: String, task: String) -> HostState {
    HostState {
        session,
        session_id,
        task,
        turns: 0,
        workdir: PathBuf::from(std::env::var("ORBIT_WORKDIR").unwrap_or_else(|_| ".".to_string())),
        mock: load_mock(),
        mock_turn: 0,
        mock_usage: std::env::var("ORBIT_MOCK_USAGE").ok().and_then(|v| {
            let parts: Vec<u64> = v.split(',').filter_map(|p| p.trim().parse().ok()).collect();
            if parts.len() == 3 {
                Some((parts[0], parts[1], parts[2]))
            } else {
                None
            }
        }),
        settings: Settings {
            max_turns: std::env::var("ORBIT_MAX_TURNS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(40),
            context_limit: std::env::var("ORBIT_CTX_LIMIT")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(128_000),
            max_cost_micros: std::env::var("ORBIT_MAX_COST")
                .ok()
                .and_then(|v| v.parse::<f64>().ok())
                .map(|usd| (usd * 1_000_000.0).round() as u64)
                .unwrap_or(0),
        },
        usage: Usage {
            input_tokens: 0,
            output_tokens: 0,
            cached_tokens: 0,
            cost_micros: 0,
        },
    }
}

fn engine() -> Result<Engine> {
    let mut config = Config::new();
    config.wasm_component_model_async(true);
    Engine::new(&config).map_err(|e| anyhow!("{e}"))
}

/// One compiled component + linker, reused by every session in this process.
pub struct Runtime {
    engine: Engine,
    component: Component,
    linker: Linker<HostState>,
}

impl Runtime {
    pub fn new(component_path: &Path) -> Result<Self> {
        let engine = engine()?;
        let component = Component::from_file(&engine, component_path).map_err(|e| {
            anyhow!("loading the agent component at {}: {e}", component_path.display())
        })?;
        let mut linker: Linker<HostState> = Linker::new(&engine);
        bindings::OrbitAgent::add_to_linker::<_, HasSelf<HostState>>(&mut linker, |s: &mut HostState| s)?;
        Ok(Self { engine, component, linker })
    }

    /// The model-facing prompt, from the component (no second artifact needed).
    pub async fn prompt(&self) -> Result<String> {
        let mut store = Store::new(
            &self.engine,
            state_for(PathBuf::new(), "prompt".into(), "prompt".into()),
        );
        let instance =
            bindings::OrbitAgent::instantiate_async(&mut store, &self.component, &self.linker).await?;
        let out = store
            .run_concurrent(async |accessor| {
                instance.freeorbit_agent_agent().call_prompt(accessor).await
            })
            .await??;
        Ok(out)
    }

    /// The component's own version line.
    pub async fn version(&self) -> Result<String> {
        let mut store = Store::new(
            &self.engine,
            state_for(PathBuf::new(), "version".into(), "version".into()),
        );
        let instance =
            bindings::OrbitAgent::instantiate_async(&mut store, &self.component, &self.linker).await?;
        let out = store
            .run_concurrent(async |accessor| {
                instance.freeorbit_agent_agent().call_version(accessor).await
            })
            .await??;
        Ok(out)
    }

    /// Run one session to completion. Each session gets its own Store and instance.
    pub async fn run(&self, task: String, session_id: String) -> Result<String> {
        let dir = crate::sessions::session_dir(&session_id);
        fs::create_dir_all(&dir)?;
        let _lock = crate::sessions::SessionLock::acquire(&session_id)?;

        let mut store = Store::new(&self.engine, state_for(dir.clone(), session_id.clone(), task.clone()));
        persist_meta(store.data(), "running", None);
        let instance =
            bindings::OrbitAgent::instantiate_async(&mut store, &self.component, &self.linker).await?;
        let result = store
            .run_concurrent(async |accessor| {
                instance
                    .freeorbit_agent_agent()
                    .call_run(accessor, task.clone())
                    .await
            })
            .await??;
        match result {
            Ok(summary) => {
                persist_meta(store.data(), "done", Some(&summary));
                Ok(summary)
            }
            Err(reason) => {
                persist_meta(store.data(), "failed", Some(&reason));
                Err(anyhow!("the agent failed: {reason}"))
            }
        }
    }
}
