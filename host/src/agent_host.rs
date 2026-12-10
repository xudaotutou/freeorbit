//! Serving the agent component's imports, then letting the guest loop.
//!
//! `execute` and `complete` are `async func` in WIT, so they are served with
//! `HostWithStore`/concurrent host functions: while a command or a model call is in
//! flight, the host can drive other sessions instead of parking a thread. `memory`,
//! `config` and `meter` stay synchronous — they are file/整 arithmetic and never wait.

use std::fs;
use std::collections::HashMap;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::time::Instant;
use std::time::Duration;

use anyhow::{anyhow, Result};
use tokio::process::Command;
use wasmtime::component::{Accessor, Component, HasSelf, Linker};
use wasmtime::{Config, Engine, Store};

pub mod bindings {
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
    mock: Option<MockScript>,

    /// Usage scripted for mock runs: (input, output, cached) tokens per turn.
    mock_usage: Option<(u64, u64, u64)>,
    settings: Settings,
    usage: Usage,
    /// Prompt tokens of the most recent call. `usage.input_tokens` is cumulative for cost;
    /// this is what the context window is measured against.
    last_input_tokens: u64,
    /// Background jobs owned by this session. Process-local by design: a resumed session
    /// starts with an empty table, and an old id is an error, not a lie.
    jobs: HashMap<u32, Job>,
    next_job: u32,
    running_jobs: usize,
    /// The human's write surface: one message per line, drained by `control.recv`.
    inbox: PathBuf,
    /// How far into the inbox this session has read.
    inbox_offset: u64,
    /// A file whose appearance asks the host to stop the command that is running.
    stop_file: PathBuf,
    /// Groups with a command in flight, so an interrupt can stop them too.
    inflight: Inflight,
    /// What a driver would need if this session ever spawns a sub-agent.
    driver_parts: Option<std::sync::Arc<crate::subagents::Parts>>,
    /// Drives this session's sub-agents. Created on the first spawn, so a session that never
    /// spawns one costs no thread at all.
    driver: Option<std::sync::Arc<crate::subagents::Driver>>,
    /// How deep this session sits in the sub-agent tree (0 = the session the user started).
    depth: u32,
    /// When this process started the session, for the elapsed-time footer.
    started: Instant,
    /// Totals from previous runs of the same session: a resume adds to them rather than
    /// resetting the session's record, and the start time never moves.
    carried: crate::sessions::Meta,
}

/// One background command. The host owns the process; the model owns what to do with it.
struct Job {
    pgid: i32,
    child_pid: i32,
    child: tokio::process::Child,
    log_rel: String,
    state: bindings::freeorbit::agent::jobs::JobState,
    /// Set when a cancel (or the per-job deadline) asked for the group to die, so a reaped
    /// process is reported as cancelled rather than exited. Shared with the deadline task.
    killed: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// The per-job deadline timer. It must be cancelled when the job ends: left pending, it
    /// fires later and signals a pgid that may by then belong to an unrelated command.
    deadline_task: Option<tokio::task::JoinHandle<()>>,
}

const MAX_JOBS: usize = 8;
const KEPT_JOBS: usize = 16;

fn job_state_running() -> bindings::freeorbit::agent::jobs::JobState {
    bindings::freeorbit::agent::jobs::JobState::Running
}

/// The generated enum does not derive PartialEq; comparing by match keeps it honest.
fn is_running(state: &bindings::freeorbit::agent::jobs::JobState) -> bool {
    matches!(state, bindings::freeorbit::agent::jobs::JobState::Running)
}

/// Bring one job's state up to date from the OS. Returns its state, or None if unknown.
fn refresh_job(state: &mut HostState, id: u32) -> Option<bindings::freeorbit::agent::jobs::JobState> {
    let (new_state, stopped) = match state.jobs.get_mut(&id) {
        None => return None,
        Some(job) => {
            if !is_running(&job.state) {
                (job.state.clone(), false)
            } else {
                match job.child.try_wait() {
                    Ok(Some(status)) => {
                        let code = status.code().unwrap_or(124) as u32;
                        // Cancelled means *we* killed it, which shows up as death by signal.
                        // A deadline that fired just after the job had already exited must
                        // not relabel a completed job as cancelled.
                        let killed = job.killed.load(std::sync::atomic::Ordering::Relaxed)
                            && status.signal().is_some();
                        if killed {
                            (bindings::freeorbit::agent::jobs::JobState::Cancelled, true)
                        } else {
                            (bindings::freeorbit::agent::jobs::JobState::Exited(code), true)
                        }
                    }
                    Ok(None) => (job_state_running(), false),
                    Err(e) => (
                        bindings::freeorbit::agent::jobs::JobState::Failed(format!("{e}")),
                        true,
                    ),
                }
            }
        }
    };
    if stopped {
        state.running_jobs = state.running_jobs.saturating_sub(1);
        if let Some(job) = state.jobs.get_mut(&id) {
            job.state = new_state.clone();
            if let Some(task) = job.deadline_task.take() {
                task.abort();
            }
        }
        // Keep the table bounded: finished jobs beyond KEPT_JOBS are forgotten, their logs stay.
        let mut finished: Vec<u32> = state
            .jobs
            .iter()
            .filter(|(_, j)| !is_running(&j.state))
            .map(|(id, _)| *id)
            .collect();
        if finished.len() > KEPT_JOBS {
            finished.sort_unstable();
            let drop_n = finished.len() - KEPT_JOBS;
            for id in finished.into_iter().take(drop_n) {
                state.jobs.remove(&id);
            }
        }
    } else if let Some(job) = state.jobs.get_mut(&id) {
        job.state = new_state.clone();
    }
    Some(new_state)
}

/// Kill every job that is still running: used when the session ends, on every path.
fn stop_all_jobs(state: &mut HostState) {
    for job in state.jobs.values_mut() {
        if is_running(&job.state) {
            signal_group(job.pgid, libc::SIGTERM);
            signal_group(job.pgid, libc::SIGKILL);
            job.killed.store(true, std::sync::atomic::Ordering::Relaxed);
            job.state = bindings::freeorbit::agent::jobs::JobState::Cancelled;
        }
        if let Some(task) = job.deadline_task.take() {
            task.abort();
        }
    }
    state.running_jobs = 0;
}

/// Where the human writes: `inbox.jsonl`, one message per line, append-only.
fn session_inbox(session: &Path) -> PathBuf {
    session.join("inbox.jsonl")
}

/// Touch this file to ask the host to stop the command that is running right now.
fn session_stop(session: &Path) -> PathBuf {
    session.join("stop")
}

/// Read whatever is new in the inbox since `offset`, as whole lines.
fn drain_inbox(path: &Path, offset: &mut u64) -> Vec<String> {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut file) = fs::File::open(path) else {
        return Vec::new();
    };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    if len <= *offset {
        // The file may have been replaced; start over rather than stall forever.
        if len < *offset {
            *offset = 0;
        } else {
            return Vec::new();
        }
    }
    if file.seek(SeekFrom::Start(*offset)).is_err() {
        return Vec::new();
    }
    let mut buf = String::new();
    if file.read_to_string(&mut buf).is_err() {
        return Vec::new();
    }
    // Keep a partial last line for the next call.
    let consumed = buf.rfind('\n').map(|i| i + 1).unwrap_or(0);
    *offset += consumed as u64;
    buf[..consumed]
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(|l| l.to_string())
        .collect()
}

fn messages_path(session: &Path) -> PathBuf {
    session.join("transcript.json")
}

/// USD per 1M tokens. In micro-dollars a token costs exactly the per-million price, so the
/// meter stays integer-only.
/// Sub-agents are opt-in: a second model loop should be a decision, not a discovery.
fn subagents_enabled() -> bool {
    std::env::var("ORBIT_SUBAGENTS")
        .map(|v| matches!(v.trim(), "1" | "true" | "yes" | "on"))
        .unwrap_or(false)
}

fn price(name: &str, default: f64) -> f64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// Write the session's meta.json from the state, so `orbitd sessions` sees real progress.
fn persist_meta(state: &HostState, status: &str, summary: Option<&str>) {
    let carried = &state.carried;
    let terminal = status != "running";
    let meta = crate::sessions::Meta {
        session: state.session_id.clone(),
        task: state.task.clone(),
        turns: carried.turns + state.turns,
        in_tokens: carried.in_tokens + state.usage.input_tokens,
        out_tokens: carried.out_tokens + state.usage.output_tokens,
        cost_usd: carried.cost_usd + state.usage.cost_micros as f64 / 1_000_000.0,
        status: status.to_string(),
        summary: summary.map(|s| s.to_string()),
        started: carried.started.clone(),
        finished: if terminal {
            Some(crate::sessions::now_iso())
        } else {
            None
        },
    };
    if let Err(e) = meta.write(&state.session) {
        eprintln!("orbitd: could not write meta.json: {e}");
    }
}

/// Charge a usage report. A gateway that reports the cost directly is trusted over our
/// own price table; otherwise tokens are priced from ORBIT_PRICE_*.
fn charge_reported(usage: &mut Usage, reported: &crate::llm::Usage) {
    usage.input_tokens = usage.input_tokens.saturating_add(reported.input);
    usage.output_tokens = usage.output_tokens.saturating_add(reported.output);
    usage.cached_tokens = usage.cached_tokens.saturating_add(reported.cached);
    if let Some(micros) = reported.cost_micros {
        usage.cost_micros = usage.cost_micros.saturating_add(micros);
    } else {
        let in_price = price("ORBIT_PRICE_IN", 0.15);
        let out_price = price("ORBIT_PRICE_OUT", 0.60);
        let cached_price = price("ORBIT_PRICE_CACHED", in_price);
        let billable_in = reported.input.saturating_sub(reported.cached);
        let micros = billable_in as f64 * in_price
            + reported.cached as f64 * cached_price
            + reported.output as f64 * out_price;
        usage.cost_micros = usage.cost_micros.saturating_add(micros.round() as u64);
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

/// Process groups that currently have a host-side command in flight.
///
/// Jobs have a table of their own, but a *foreground* command's group would otherwise be
/// invisible: dropping the future kills only the child we spawned, so a `make` tree would
/// survive a Ctrl-C. Registering the group makes "stop everything" mean everything.
/// Process groups that currently have a host-side command in flight.
///
/// Two levels, because both questions get asked:
///
/// - "is this process a stray?" is asked about the **whole session tree**, so a sub-agent's
///   command must look owned to its siblings' reaper;
/// - "stop what I own" is asked about **one session**, so a sub-agent finishing must not kill
///   its sibling's command. (It did, before this split: the shared registry made a finished
///   child reap a running sibling, which showed up as a command dying with exit 124.)
#[derive(Clone, Default)]
pub struct Inflight {
    /// Groups this session started.
    own: std::sync::Arc<std::sync::Mutex<Vec<i32>>>,
    /// Groups started anywhere in the tree. Also `own` for the session that owns the tree.
    shared: std::sync::Arc<std::sync::Mutex<Vec<i32>>>,
}

pub struct InflightGuard {
    own: std::sync::Arc<std::sync::Mutex<Vec<i32>>>,
    shared: std::sync::Arc<std::sync::Mutex<Vec<i32>>>,
    pgid: i32,
}

fn push_unique(list: &std::sync::Arc<std::sync::Mutex<Vec<i32>>>, pgid: i32) {
    if let Ok(mut groups) = list.lock() {
        if !groups.contains(&pgid) {
            groups.push(pgid);
        }
    }
}

fn drop_group(list: &std::sync::Arc<std::sync::Mutex<Vec<i32>>>, pgid: i32) {
    if let Ok(mut groups) = list.lock() {
        groups.retain(|g| *g != pgid);
    }
}

fn snapshot(list: &std::sync::Arc<std::sync::Mutex<Vec<i32>>>) -> Vec<i32> {
    list.lock().map(|g| g.clone()).unwrap_or_default()
}

impl Inflight {
    /// The registry for a session that owns its tree. `own` stays separate from `shared` even
    /// here, or "stop what I own" would stop the whole tree — which killed a sibling's command
    /// mid-run the first time this was written.
    pub fn new() -> Self {
        Self {
            own: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            shared: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
        }
    }

    /// A registry for a sub-agent: its own groups plus the tree's.
    pub fn child_of(&self) -> Self {
        Self {
            own: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            shared: self.shared.clone(),
        }
    }

    pub fn add(&self, pgid: i32) -> InflightGuard {
        push_unique(&self.own, pgid);
        push_unique(&self.shared, pgid);
        InflightGuard {
            own: self.own.clone(),
            shared: self.shared.clone(),
            pgid,
        }
    }

    /// Groups this session is running.
    pub fn known(&self) -> Vec<i32> {
        snapshot(&self.own)
    }

    /// Groups anywhere in the tree, for stray detection.
    pub fn known_tree(&self) -> Vec<i32> {
        let mut all = snapshot(&self.shared);
        for pgid in snapshot(&self.own) {
            if !all.contains(&pgid) {
                all.push(pgid);
            }
        }
        all
    }

    /// Stop what **this** session started.
    pub fn kill_own(&self) {
        for pgid in snapshot(&self.own) {
            signal_group(pgid, libc::SIGTERM);
            signal_group(pgid, libc::SIGKILL);
        }
    }

    /// Stop everything in the tree: only the session that owns it should do this.
    pub fn kill_all(&self) {
        for pgid in self.known_tree() {
            signal_group(pgid, libc::SIGTERM);
            signal_group(pgid, libc::SIGKILL);
        }
    }
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        // A sibling may still own the same group id, so only drop what we recorded here.
        drop_group(&self.own, self.pgid);
        drop_group(&self.shared, self.pgid);
    }
}

async fn pump_output(
    mut reader: impl tokio::io::AsyncRead + Unpin + Send + 'static,
    tx: tokio::sync::mpsc::Sender<Vec<u8>>,
) {
    use tokio::io::AsyncReadExt;
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => {
                if tx.send(buf[..n].to_vec()).await.is_err() {
                    break;
                }
            }
            Err(_) => break,
        }
    }
}

/// Keep the tail of a long output; the model wants the failure, not a gigabyte.
fn trim_tail(text: &mut String, cap: usize) {
    if text.len() <= cap {
        return;
    }
    let mut cut = text.len() - cap;
    while cut < text.len() && !text.is_char_boundary(cut) {
        cut += 1;
    }
    text.drain(..cut);
}

/// `bash -lc` while watching its output, stopping the moment it contains `stop_on`.
///
/// A build that fails in the first two seconds should end in the first two seconds, not at
/// its deadline. The command is still a process group, so stopping it stops its whole tree.
async fn run_shell_watch(
    workdir: &Path,
    shell: &str,
    timeout_s: u32,
    stop_on: &str,
    inflight: &Inflight,
    session: &Path,
) -> Result<(u32, String, bool)> {
    let (transcript, session_dir) = session_env(session);
    let mut command = Command::new("bash");
    command
        .arg("-lc")
        .arg(shell)
        .current_dir(workdir)
        .env("ORBIT_TRANSCRIPT", transcript)
        .env("ORBIT_SESSION_DIR", session_dir.clone())
        .env("ORBIT_INBOX", format!("{session_dir}/inbox.jsonl"))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    let mut child = command
        .spawn()
        .map_err(|e| anyhow!("spawning the command: {e}"))?;
    let pgid = child.id().map(|id| id as i32);
    let _registered = pgid.map(|pgid| inflight.add(pgid));
    clear_stale_stop(session);
    let mut stop_flag = None;
    let mut stop_task = None;
    if let Some(pgid) = pgid {
        let (flag, task) = watch_for_stop(pgid, session_stop(session));
        stop_flag = Some(flag);
        stop_task = Some(task);
    }
    let stopped = stop_flag;

    let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
    if let Some(stdout) = child.stdout.take() {
        let tx = tx.clone();
        tokio::spawn(pump_output(stdout, tx));
    }
    if let Some(stderr) = child.stderr.take() {
        let tx = tx.clone();
        tokio::spawn(pump_output(stderr, tx));
    }
    drop(tx);

    let deadline = Instant::now() + std::time::Duration::from_secs(timeout_s.max(1) as u64);
    let mut text = String::new();
    let mut matched = false;
    let mut timed_out = false;
    let status = loop {
        tokio::select! {
            status = child.wait() => break status.ok(),
            chunk = rx.recv() => {
                if let Some(bytes) = chunk {
                    text.push_str(&String::from_utf8_lossy(&bytes));
                    trim_tail(&mut text, 256 * 1024);
                    if !stop_on.is_empty() && text.contains(stop_on) {
                        matched = true;
                        if let Some(pgid) = pgid {
                            signal_group(pgid, libc::SIGTERM);
                            signal_group(pgid, libc::SIGKILL);
                        }
                        let _ = tokio::time::timeout(
                            std::time::Duration::from_secs(5),
                            child.wait(),
                        )
                        .await;
                        break None;
                    }
                }
            }
            _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => {
                timed_out = true;
                if let Some(pgid) = pgid {
                    signal_group(pgid, libc::SIGTERM);
                    signal_group(pgid, libc::SIGKILL);
                }
                let _ = tokio::time::timeout(std::time::Duration::from_secs(5), child.wait()).await;
                break None;
            }
        }
    };

    // Collect whatever the pipes still hold, briefly.
    let drain_until = Instant::now() + std::time::Duration::from_millis(200);
    while Instant::now() < drain_until {
        match tokio::time::timeout(std::time::Duration::from_millis(50), rx.recv()).await {
            Ok(Some(bytes)) => {
                text.push_str(&String::from_utf8_lossy(&bytes));
                trim_tail(&mut text, 256 * 1024);
            }
            _ => break,
        }
    }

    // The watcher must not outlive the command: a leftover task polls forever, holds a pgid
    // that may later belong to something else, and a stray stop file would then kill it.
    if let Some(task) = stop_task.take() {
        task.abort();
    }
    let code = status.and_then(|s| s.code()).unwrap_or(124) as u32;
    if stopped
        .map(|flag| flag.load(std::sync::atomic::Ordering::Relaxed))
        .unwrap_or(false)
    {
        text.push_str("\n[stopped by the human]");
        return Ok((130, text, false));
    }
    if matched {
        text.push_str(&format!("\n[stopped early: output matched {stop_on:?}]"));
    } else if timed_out {
        text.push_str(&format!("\n[killed after {timeout_s}s timeout]"));
    }
    Ok((code, text, matched))
}

/// Watch for the human's stop request while a command runs.
///
/// Touching `<session>/stop` asks the host to end the command that is running now: that is
/// a person's brake, not a model affordance, so it arrives as a normal exit code the model
/// can read rather than as a cancelled run.
/// The stop watcher returns its flag **and its task handle**: the caller aborts the handle
/// when the command ends. Without that, every command in a session leaves a task polling
/// twice a second forever, holding a pgid that may later belong to something else — a stale
/// signal aimed at a reused pid kills an unrelated process group.
fn watch_for_stop(
    pgid: i32,
    stop_file: PathBuf,
) -> (
    std::sync::Arc<std::sync::atomic::AtomicBool>,
    tokio::task::JoinHandle<()>,
) {
    let stopped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = stopped.clone();
    let task = tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            if stop_file.exists() {
                let _ = fs::remove_file(&stop_file);
                flag.store(true, std::sync::atomic::Ordering::Relaxed);
                signal_group(pgid, libc::SIGTERM);
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                signal_group(pgid, libc::SIGKILL);
                return;
            }
        }
    });
    (stopped, task)
}

/// Drop a stop request that arrived while nothing was running.
///
/// The file is a brake for whoever is running now; left over, it would kill the *next*
/// command before it starts.
fn clear_stale_stop(session: &Path) {
    let _ = fs::remove_file(session_stop(session));
}

/// Does this process group still exist?
///
/// `kill(-pgid, 0)` asks the kernel without signalling anything. A deadline timer that fires
/// after its job already ended must not claim it cancelled something — and must not signal a
/// group id that may since have been reused.
#[cfg(unix)]
fn group_alive(pgid: i32) -> bool {
    unsafe { libc::kill(-pgid, 0) == 0 }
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
        _ = tokio::time::sleep(std::time::Duration::from_millis(500)) => {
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
/// Environment every command inherits: where its transcript is, so the model can edit it.
fn session_env(session: &Path) -> (String, String) {
    (
        messages_path(session).to_string_lossy().to_string(),
        session.to_string_lossy().to_string(),
    )
}

async fn run_shell(
    workdir: &Path,
    shell: &str,
    timeout_s: u32,
    inflight: &Inflight,
    session: &Path,
) -> Result<(u32, String)> {
    let (transcript, session_dir) = session_env(session);
    let mut command = Command::new("bash");
    command
        .arg("-lc")
        .arg(shell)
        .current_dir(workdir)
        .env("ORBIT_TRANSCRIPT", transcript)
        .env("ORBIT_SESSION_DIR", session_dir.clone())
        .env("ORBIT_INBOX", format!("{session_dir}/inbox.jsonl"))
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    let mut child = command
        .spawn()
        .map_err(|e| anyhow!("spawning the command: {e}"))?;
    let pgid = child.id().map(|id| id as i32);
    // Hold the registration until this function returns, so an interrupt can find it.
    let _registered = pgid.map(|pgid| inflight.add(pgid));
    clear_stale_stop(session);
    let mut stop_flag = None;
    let mut stop_task = None;
    if let Some(pgid) = pgid {
        let (flag, task) = watch_for_stop(pgid, session_stop(session));
        stop_flag = Some(flag);
        stop_task = Some(task);
    }
    let stopped = stop_flag;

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

    // Both pipes at once: serially, a stray holding one of them doubles the penalty.
    let (out_bytes, err_bytes) = tokio::join!(drain(out_task), drain(err_task));
    let mut text = String::from_utf8_lossy(&out_bytes).into_owned();
    text.push_str(&String::from_utf8_lossy(&err_bytes));
    let human_stopped = stopped
        .map(|flag| flag.load(std::sync::atomic::Ordering::Relaxed))
        .unwrap_or(false);
    if human_stopped {
        text.push_str("\n[stopped by the human]");
        return Ok((130, text));
    }
    if let Some(task) = stop_task.take() {
        task.abort();
    }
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
        let mut usage = self.usage.clone();
        usage.elapsed_ms = self.started.elapsed().as_millis() as u64;
        usage.last_input_tokens = self.last_input_tokens;
        usage
    }
}

// The async interfaces still have a marker `Host` trait that the projection (`HasSelf`)
// must satisfy; the real work is in `HostWithStore` below.
impl bindings::freeorbit::agent::control::Host for HostState {}
impl bindings::freeorbit::agent::executor::Host for HostState {}
impl bindings::freeorbit::agent::llm::Host for HostState {}

// ---- asynchronous imports ------------------------------------------------------------

impl bindings::freeorbit::agent::control::HostWithStore<HostState> for HasSelf<HostState> {
    /// Park this coroutine until the human writes a line, or the deadline expires.
    ///
    /// The wait is the host's: it sleeps in the async runtime, so a session sitting on this
    /// call costs no thread and no guest time. `none` is a normal answer, not an error.
    fn recv(
        accessor: &Accessor<HostState, Self>,
        timeout_s: u32,
    ) -> impl std::future::Future<Output = Option<String>> + Send {
        let (inbox, mut offset) = accessor.with(|mut access| {
            let state = access.data_mut();
            (state.inbox.clone(), state.inbox_offset)
        });
        async move {
            if std::env::var_os("ORBIT_DEBUG_INBOX").is_some() {
                eprintln!("orbitd: control.recv start timeout={timeout_s}s");
            }
            let deadline = Instant::now() + std::time::Duration::from_secs(timeout_s.max(1) as u64);
            loop {
                let lines = drain_inbox(&inbox, &mut offset);
                if std::env::var_os("ORBIT_DEBUG_INBOX").is_some() && !lines.is_empty() {
                    eprintln!("orbitd: control.recv got {} line(s)", lines.len());
                }
                if let Some(line) = lines.into_iter().next() {
                    accessor.with(|mut access| {
                        access.data_mut().inbox_offset = offset;
                    });
                    return Some(line);
                }
                if Instant::now() >= deadline {
                    accessor.with(|mut access| {
                        access.data_mut().inbox_offset = offset;
                    });
                    return None;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        }
    }
}

impl bindings::freeorbit::agent::executor::HostWithStore<HostState> for HasSelf<HostState> {
    fn execute(
        accessor: &Accessor<HostState, Self>,
        shell: String,
        timeout_s: u32,
    ) -> impl std::future::Future<Output = Result<ExecResult, String>> + Send {
        let (workdir, session, inflight) = accessor.with(|mut access| {
            let state = access.data_mut();
            (
                state.workdir.clone(),
                state.session.clone(),
                state.inflight.clone(),
            )
        });
        async move {
            let log_dir = session.join("log");
            let _ = fs::create_dir_all(&log_dir);
            let (code, output) = run_shell(&workdir, &shell, timeout_s, &inflight, &session)
                .await
                .map_err(|e| e.to_string())?;
            // A command can leave a `setsid` escapee behind; it has no owner, so take it.
            let known = accessor.with(|mut access| known_pids(access.data_mut()));
            sweep_with(known).await;
            if let Ok(mut f) = fs::File::create(log_dir.join("last-command.txt")) {
                use std::io::Write;
                let _ = writeln!(f, "$ {shell}\n{output}");
            }
            Ok(ExecResult {
                exit_code: code,
                output,
                stopped_early: false,
            })
        }
    }

    /// Run a command and stop it as soon as its output contains `stop_on`.
    fn execute_until(
        accessor: &Accessor<HostState, Self>,
        shell: String,
        timeout_s: u32,
        stop_on: String,
    ) -> impl std::future::Future<Output = Result<ExecResult, String>> + Send {
        let (workdir, session, inflight) = accessor.with(|mut access| {
            let state = access.data_mut();
            (
                state.workdir.clone(),
                state.session.clone(),
                state.inflight.clone(),
            )
        });
        async move {
            let (code, output, stopped_early) =
                run_shell_watch(&workdir, &shell, timeout_s, &stop_on, &inflight, &session)
                    .await
                    .map_err(|e| e.to_string())?;
            let log_dir = session.join("log");
            let _ = fs::create_dir_all(&log_dir);
            if let Ok(mut f) = fs::File::create(log_dir.join("last-command.txt")) {
                use std::io::Write;
                let _ = writeln!(f, "$ {shell}\n{output}");
            }
            let known = accessor.with(|mut access| known_pids(access.data_mut()));
            sweep_with(known).await;
            Ok(ExecResult {
                exit_code: code,
                output,
                stopped_early,
            })
        }
    }

    /// Several commands at once: spawned together, results reassembled in input order.
    fn execute_many(
        accessor: &Accessor<HostState, Self>,
        commands: Vec<bindings::freeorbit::agent::executor::Command>,
    ) -> impl std::future::Future<Output = Vec<Result<ExecResult, String>>> + Send {
        let (workdir, session, inflight) = accessor.with(|mut access| {
            let state = access.data_mut();
            (
                state.workdir.clone(),
                state.session.clone(),
                state.inflight.clone(),
            )
        });
        async move {
            let n = commands.len();
            let session_for_log = session.clone();
            let mut set = tokio::task::JoinSet::new();
            for (i, command) in commands.into_iter().enumerate() {
                let workdir = workdir.clone();
                let inflight = inflight.clone();
                let session = session.clone();
                set.spawn(async move {
                    let result = run_shell(&workdir, &command.shell, command.timeout_s, &inflight, &session)
                        .await
                        .map(|(code, output)| ExecResult {
                            exit_code: code,
                            output,
                            stopped_early: false,
                        })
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
            let log_dir = session_for_log.join("log");
            let _ = fs::create_dir_all(&log_dir);
            let known = accessor.with(|mut access| known_pids(access.data_mut()));
            sweep_with(known).await;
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
            let task = state.task.clone();
            let line = match &mut state.mock {
                Some(script) => script.next_for(&task),
                None => None,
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
                    state.turns += 1;
                    match mock_usage {
                        Some((i, o, c)) => {
                            // The scripted usage is what this call "reported", so the context
                            // reading follows the same path a real provider would.
                            state.last_input_tokens = i;
                            charge(&mut state.usage, i, o, c)
                        }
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
            // The client owns provider shapes, retries and error classification; this
            // call is blocking, so it runs off the async worker.
            let client = match crate::llm::Client::from_env() {
                Ok(client) => client,
                Err(e) => return Err(format!("bad-request: {e}")),
            };
            let messages_for_client = messages.clone();
            let completion = match tokio::task::spawn_blocking(move || {
                client.complete(&messages_for_client)
            })
            .await
            {
                Ok(result) => result,
                Err(e) => return Err(format!("network: the request task failed: {e}")),
            };
            let completion = match completion {
                Ok(completion) => completion,
                Err(err) => return Err(err.render()),
            };
            accessor.with(|mut access| {
                let state = access.data_mut();
                state.turns += 1;
                let usage = &completion.usage;
                if usage.input > 0 {
                    state.last_input_tokens = usage.input;
                }
                if usage.input == 0 && usage.output == 0 {
                    // Nothing reported: estimate so the ceiling stays meaningful.
                    charge(
                        &mut state.usage,
                        messages.len() as u64 / 4,
                        completion.text.len() as u64 / 4,
                        0,
                    );
                } else {
                    charge_reported(&mut state.usage, usage);
                }
                persist_meta(state, "running", None);
            });
            match completion.finish {
                crate::llm::Finish::Finished => Ok(completion.text),
                crate::llm::Finish::Truncated => Err(format!(
                    "truncated: the reply hit the output limit after {} tokens; answer with a shorter reply",
                    completion.usage.output
                )),
                crate::llm::Finish::Refused(reason) => Err(format!("refused: {reason}")),
                crate::llm::Finish::ToolCall => Err(
                    "tool-call: this runtime does not use tool calling; reply with exactly one JSON object"
                        .to_string(),
                ),
            }
        }
    }
}


// ---- run ------------------------------------------------------------------------------

impl bindings::freeorbit::agent::jobs::Host for HostState {}

impl bindings::freeorbit::agent::jobs::HostWithStore<HostState> for HasSelf<HostState> {
    fn spawn(
        accessor: &Accessor<HostState, Self>,
        shell: String,
        timeout_s: u32,
    ) -> impl std::future::Future<
        Output = Result<bindings::freeorbit::agent::jobs::Job, String>,
    > + Send {
        let (workdir, session, id, running) = accessor.with(|mut access| {
            let state = access.data_mut();
            let id = state.next_job;
            (
                state.workdir.clone(),
                state.session.clone(),
                id,
                state.running_jobs,
            )
        });
        async move {
            if running >= MAX_JOBS {
                return Err(format!(
                    "too many background jobs (max {MAX_JOBS}); wait for or cancel one first"
                ));
            }
            let dir = session.join("log/jobs");
            fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
            let log_abs = dir.join(format!("{id}.out"));
            let log_rel = format!("log/jobs/{id}.out");
            // One append-mode file for both streams: interleaved like a terminal, and it
            // keeps growing on disk instead of in the transcript.
            let out = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&log_abs)
                .map_err(|e| e.to_string())?;
            let err = out.try_clone().map_err(|e| e.to_string())?;

            let (transcript, session_dir) = session_env(&session);
            let mut command = Command::new("bash");
            command
                .arg("-lc")
                .arg(&shell)
                .current_dir(&workdir)
                .env("ORBIT_TRANSCRIPT", transcript)
                .env("ORBIT_SESSION_DIR", session_dir)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::from(out))
                .stderr(std::process::Stdio::from(err))
                .kill_on_drop(true);
            #[cfg(unix)]
            command.process_group(0);
            let mut child = command
                .spawn()
                .map_err(|e| format!("spawning the command: {e}"))?;
            let pgid = child.id().map(|p| p as i32).unwrap_or(0);
            let child_pid = pgid;
            let killed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));

            // The per-job deadline is the model's own choice of how long this deserves.
            let deadline_killed = killed.clone();
            let deadline = std::time::Duration::from_secs(timeout_s.max(1) as u64);
            let deadline_task = tokio::spawn(async move {
                tokio::time::sleep(deadline).await;
                // The job may have finished between polls; then there is nothing to cancel
                // and claiming otherwise would mislabel a completed job as cancelled.
                if !group_alive(pgid) {
                    return;
                }
                deadline_killed.store(true, std::sync::atomic::Ordering::Relaxed);
                signal_group(pgid, libc::SIGTERM);
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                signal_group(pgid, libc::SIGKILL);
            });

            accessor.with(|mut access| {
                let state = access.data_mut();
                state.next_job = state.next_job.wrapping_add(1);
                state.running_jobs += 1;
                state.jobs.insert(
                    id,
                    Job {
                        pgid,
                        child_pid,
                        child,
                        log_rel: log_rel.clone(),
                        state: job_state_running(),
                        killed,
                        deadline_task: Some(deadline_task),
                    },
                );
            });
            Ok(bindings::freeorbit::agent::jobs::Job {
                id,
                state: job_state_running(),
                log: log_rel,
            })
        }
    }

    fn poll(
        accessor: &Accessor<HostState, Self>,
        id: u32,
    ) -> impl std::future::Future<
        Output = Result<bindings::freeorbit::agent::jobs::JobState, String>,
    > + Send {
        let state = accessor.with(|mut access| refresh_job(access.data_mut(), id));
        async move { state.ok_or_else(|| unknown_job(id)) }
    }

    fn wait(
        accessor: &Accessor<HostState, Self>,
        id: u32,
        timeout_s: u32,
    ) -> impl std::future::Future<
        Output = Result<bindings::freeorbit::agent::jobs::JobState, String>,
    > + Send {
        async move {
            let deadline = Instant::now() + std::time::Duration::from_secs(timeout_s.max(1) as u64);
            loop {
                let state = accessor.with(|mut access| refresh_job(access.data_mut(), id));
                let Some(state) = state else {
                    return Err(unknown_job(id));
                };
                if !is_running(&state) || Instant::now() >= deadline {
                    return Ok(state);
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        }
    }

    fn cancel(
        accessor: &Accessor<HostState, Self>,
        id: u32,
    ) -> impl std::future::Future<
        Output = Result<bindings::freeorbit::agent::jobs::JobState, String>,
    > + Send {
        let known = accessor.with(|mut access| {
            let state = access.data_mut();
            let pgid = state.jobs.get(&id).map(|job| job.pgid);
            if let Some(job) = state.jobs.get_mut(&id) {
                job.killed
                    .store(true, std::sync::atomic::Ordering::Relaxed);
            }
            pgid
        });
        async move {
            let Some(pgid) = known else {
                return Err(unknown_job(id));
            };
            signal_group(pgid, libc::SIGTERM);
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            signal_group(pgid, libc::SIGKILL);
            for _ in 0..100 {
                match accessor.with(|mut access| refresh_job(access.data_mut(), id)) {
                    Some(state) if !is_running(&state) => {
                        let known = accessor.with(|mut access| known_pids(access.data_mut()));
                        sweep_with(known).await;
                        return Ok(state);
                    }
                    Some(_) => tokio::time::sleep(std::time::Duration::from_millis(20)).await,
                    None => return Err(unknown_job(id)),
                }
            }
            Err(format!("job {id} did not stop within 2s"))
        }
    }

    fn all(
        accessor: &Accessor<HostState, Self>,
    ) -> impl std::future::Future<
        Output = Vec<bindings::freeorbit::agent::jobs::Job>,
    > + Send {
        let jobs = accessor.with(|mut access| {
            let state = access.data_mut();
            let mut ids: Vec<u32> = state.jobs.keys().copied().collect();
            ids.sort_unstable();
            let mut out = Vec::new();
            for id in ids {
                let Some(state_now) = refresh_job(state, id) else {
                    continue;
                };
                let log = state
                    .jobs
                    .get(&id)
                    .map(|job| job.log_rel.clone())
                    .unwrap_or_default();
                out.push(bindings::freeorbit::agent::jobs::Job {
                    id,
                    state: state_now,
                    log,
                });
            }
            out
        });
        async move { jobs }
    }
}

/// Resolves on SIGINT or SIGTERM, so a run can record that it was interrupted.
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => (),
                _ = term.recv() => (),
            }
        } else {
            let _ = tokio::signal::ctrl_c().await;
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// Every pid/process group the session is deliberately running: jobs plus in-flight commands.
fn known_pids(state: &HostState) -> std::collections::HashSet<i32> {
    let mut known: std::collections::HashSet<i32> = state.inflight.known_tree().into_iter().collect();
    for job in state.jobs.values() {
        known.insert(job.child_pid);
        known.insert(job.pgid);
    }
    known.remove(&0);
    known
}

/// Kill and reap anything that calls itself our child but belongs to no command.
async fn sweep_with(known: std::collections::HashSet<i32>) {
    if std::env::var_os("ORBIT_SWEEP_DEBUG").is_some() {
        eprintln!(
            "orbitd: sweep debug mode={} children={} known={:?}",
            crate::reaper::mode(),
            crate::reaper::child_count(),
            known
        );
        for line in crate::reaper::describe_children() {
            eprintln!("orbitd:   child {line}");
        }
    }
    let swept = crate::reaper::sweep(&known).await;
    // Reaping a zombie is bookkeeping; killing something is news.
    if swept.killed > 0 {
        eprintln!(
            "orbitd: reclaimed {} stray process(es), reaped {}",
            swept.killed, swept.reaped
        );
    }
}

impl bindings::freeorbit::agent::subagents::Host for HostState {}

impl bindings::freeorbit::agent::subagents::HostWithStore<HostState> for HasSelf<HostState> {
    fn spawn(
        accessor: &Accessor<HostState, Self>,
        task: String,
        workdir: Option<String>,
    ) -> impl std::future::Future<
        Output = Result<bindings::freeorbit::agent::subagents::Agent, String>,
    > + Send {
        let outcome = accessor.with(|mut access| {
            let state = access.data_mut();
            if !state.settings.subagents {
                return Err(
                    "sub-agents are disabled for this run (set ORBIT_SUBAGENTS=1 to allow them)"
                        .to_string(),
                );
            }
            let driver = match (&state.driver, &state.driver_parts) {
                (Some(driver), _) => Some(driver.clone()),
                (None, Some(parts)) => {
                    let created = crate::subagents::Driver::new(parts.clone());
                    state.driver = Some(created.clone());
                    Some(created)
                }
                (None, None) => None,
            };
            match &driver {
                None => Err("this session cannot spawn sub-agents".to_string()),
                Some(driver) => {
                    // Each sub-agent gets its own session directory inside the parent's.
                    let id_dir = format!(
                        "{}/agents/agent-{}",
                        state.session_id,
                        driver.peek_next_id()
                    );
                    let session = crate::sessions::session_dir(&id_dir)
                        .to_string_lossy()
                        .to_string();
                    let depth = state.depth;
                    driver.spawn(task.clone(), session, depth, workdir.clone())
                }
            }
        });
        async move { outcome }
    }

    fn poll(
        accessor: &Accessor<HostState, Self>,
        id: u32,
    ) -> impl std::future::Future<
        Output = Result<bindings::freeorbit::agent::subagents::AgentState, String>,
    > + Send {
        let outcome = accessor.with(|mut access| match &access.data_mut().driver {
            None => Err("this session has no sub-agents".to_string()),
            Some(driver) => driver.state(id),
        });
        async move { outcome }
    }

    fn wait(
        accessor: &Accessor<HostState, Self>,
        id: u32,
        timeout_s: u32,
    ) -> impl std::future::Future<
        Output = Result<bindings::freeorbit::agent::subagents::AgentState, String>,
    > + Send {
        let driver = accessor.with(|mut access| access.data_mut().driver.clone());
        async move {
            match driver {
                None => Err("this session has no sub-agents".to_string()),
                Some(driver) => driver.wait(id, timeout_s).await,
            }
        }
    }

    fn cancel(
        accessor: &Accessor<HostState, Self>,
        id: u32,
    ) -> impl std::future::Future<
        Output = Result<bindings::freeorbit::agent::subagents::AgentState, String>,
    > + Send {
        let outcome = accessor.with(|mut access| match &access.data_mut().driver {
            None => Err("this session has no sub-agents".to_string()),
            Some(driver) => driver.cancel(id),
        });
        async move { outcome }
    }

    fn all(
        accessor: &Accessor<HostState, Self>,
    ) -> impl std::future::Future<
        Output = Vec<bindings::freeorbit::agent::subagents::Agent>,
    > + Send {
        let agents = accessor.with(|mut access| match &access.data_mut().driver {
            None => Vec::new(),
            Some(driver) => driver.all(),
        });
        async move { agents }
    }
}

fn unknown_job(id: u32) -> String {
    format!("unknown job {id} (background jobs do not survive a process restart)")
}

fn mock_reply(line: &str) -> String {
    // A mock reply is the model's raw text: JSON escapes inside it stay JSON escapes.
    line.trim_end_matches('\\').to_string()
}

/// A scripted model with one cursor per task.
///
/// `@key=<task>` lines belong to that exact task; the rest belong to every other task. The
/// HTTP mock speaks the same syntax, so a test reads the same either way. Without the split a
/// parent and its sub-agent would consume one script and get each other's replies.
struct MockScript {
    scripts: HashMap<String, Vec<String>>,
    cursors: HashMap<String, usize>,
}

impl MockScript {
    fn load(text: &str) -> Self {
        let mut scripts: HashMap<String, Vec<String>> = HashMap::new();
        for line in text.lines().filter(|l| !l.is_empty()) {
            let mut key = "default".to_string();
            let mut body = line;
            if let Some(rest) = line.strip_prefix("@key=") {
                match rest.find(" {") {
                    Some(cut) => {
                        key = rest[..cut].trim().to_string();
                        body = &rest[cut + 1..];
                    }
                    None => {
                        key = rest.trim().to_string();
                        body = "{}";
                    }
                }
            }
            scripts.entry(key).or_default().push(body.to_string());
        }
        Self {
            scripts,
            cursors: HashMap::new(),
        }
    }

    fn next_for(&mut self, task: &str) -> Option<String> {
        let key = if self.scripts.contains_key(task.trim()) {
            task.trim().to_string()
        } else {
            "default".to_string()
        };
        let script = self.scripts.get(&key)?;
        let cursor = self.cursors.entry(key).or_insert(0);
        let line = script.get(*cursor)?.clone();
        *cursor += 1;
        Some(line)
    }
}

fn load_mock() -> Option<MockScript> {
    let path = std::env::var_os("ORBIT_MOCK")?;
    let text = fs::read_to_string(path).ok()?;
    Some(MockScript::load(&text))
}

fn state_for(
    session: PathBuf,
    session_id: String,
    task: String,
    carried: crate::sessions::Meta,
) -> HostState {
    let inbox = session_inbox(&session);
    let stop_file = session_stop(&session);
    HostState {
        session,
        session_id,
        task,
        turns: 0,
        workdir: PathBuf::from(std::env::var("ORBIT_WORKDIR").unwrap_or_else(|_| ".".to_string())),
        mock: load_mock(),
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
            // Prefer the model's own window, so a 32k model is not budgeted as 128k.
            context_limit: crate::llm::resolve_context_limit() as u32,
            subagents: subagents_enabled(),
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
            elapsed_ms: 0,
            last_input_tokens: 0,
        },
        last_input_tokens: 0,
        jobs: HashMap::new(),
        next_job: 1,
        running_jobs: 0,
        inbox,
        inbox_offset: 0,
        stop_file,
        inflight: Inflight::default(),
        driver_parts: None,
        driver: None,
        depth: 0,
        started: Instant::now(),
        carried,
    }
}

fn engine() -> Result<Engine> {
    let mut config = Config::new();
    config.wasm_component_model_async(true);
    Engine::new(&config).map_err(|e| anyhow!("{e}"))
}

/// One compiled component + linker, reused by every session in this process.
/// Run one sub-agent to completion. Called on the driver thread — never from inside another
/// store's event loop, which wasmtime forbids.
#[allow(clippy::too_many_arguments)]
pub async fn run_subagent(
    driver: std::sync::Arc<crate::subagents::Driver>,
    engine: &Engine,
    component: &Component,
    linker: &Linker<HostState>,
    task: String,
    session: String,
    id: u32,
    inflight: Inflight,
    depth: u32,
    workdir: Option<String>,
) -> Result<String, String> {
    let dir = PathBuf::from(&session);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let carried = crate::sessions::Meta::load(&session)
        .unwrap_or_else(|| crate::sessions::Meta::new(&session, &task));
    let mut state = state_for(dir, session.clone(), task.clone(), carried);
    if let Some(dir) = workdir {
        // Relative paths resolve against the parent's directory, so "work/a" means the same
        // thing to the model whichever agent reads it.
        let resolved = if Path::new(&dir).is_absolute() {
            PathBuf::from(&dir)
        } else {
            state.workdir.join(&dir)
        };
        if let Err(e) = fs::create_dir_all(&resolved) {
            return Err(format!("creating the sub-agent workdir {}: {e}", resolved.display()));
        }
        state.workdir = resolved;
    }
    state.depth = depth;
    // One driver thread serves the whole tree; the depth lives on the entry, so a child
    // knows its own level without getting a thread of its own.
    state.driver_parts = Some(driver.parts());
    state.driver = Some(driver);
    // The tree shares one registry, so the parent's reaper recognises this child's commands.
    state.inflight = inflight;
    let mut store = Store::new(engine, state);
    persist_meta(store.data(), "running", None);

    let instance = bindings::OrbitAgent::instantiate_async(&mut store, component, linker)
        .await
        .map_err(|e| format!("instantiating sub-agent {id}: {e}"))?;
    let result = store
        .run_concurrent(async |accessor| {
            instance
                .freeorbit_agent_agent()
                .call_run(accessor, task.clone())
                .await
        })
        .await
        .map_err(|e| format!("driving sub-agent {id}: {e}"))?
        .map_err(|e| format!("sub-agent {id} failed: {e}"))?;
    stop_all_jobs(store.data_mut());
    store.data().inflight.kill_own();
    match &result {
        Ok(summary) => persist_meta(store.data(), "done", Some(summary)),
        Err(reason) => persist_meta(store.data(), "failed", Some(reason)),
    }
    result
}

pub struct Runtime {
    engine: Engine,
    component: Component,
    linker: Linker<HostState>,
}

impl Runtime {
    pub fn new(component_path: &Path) -> Result<Self> {
        // Own the whole descendant tree: orphans come to us, and a sweep can find strays.
        crate::reaper::become_subreaper();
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
            state_for(
                PathBuf::new(),
                "prompt".into(),
                "prompt".into(),
                crate::sessions::Meta::new("prompt", "prompt"),
            ),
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
            state_for(
                PathBuf::new(),
                "version".into(),
                "version".into(),
                crate::sessions::Meta::new("version", "version"),
            ),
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

        // A resumed session keeps its start time and adds to its own counters.
        let mut carried = crate::sessions::Meta::load(&session_id)
            .unwrap_or_else(|| crate::sessions::Meta::new(&session_id, &task));
        carried.task = task.clone();
        carried.finished = None;
        let mut store = Store::new(
            &self.engine,
            state_for(dir.clone(), session_id.clone(), task.clone(), carried),
        );
        // The parts to build a sub-agent driver with; the driver thread itself is created
        // only if the model actually spawns one.
        let tree_inflight = store.data().inflight.clone();
        store.data_mut().driver_parts = Some(std::sync::Arc::new(
            crate::subagents::Parts {
                engine: self.engine.clone(),
                component: self.component.clone(),
                linker: self.linker.clone(),
                inflight: tree_inflight,
            },
        ));
        persist_meta(store.data(), "running", None);
        let instance =
            bindings::OrbitAgent::instantiate_async(&mut store, &self.component, &self.linker).await?;
        let work = store.run_concurrent(async |accessor| {
            instance
                .freeorbit_agent_agent()
                .call_run(accessor, task.clone())
                .await
        });
        let result = tokio::select! {
            result = work => result??,
            _ = shutdown_signal() => {
                // A Ctrl-C must not leave the record saying "running", nor anything alive.
                stop_all_jobs(store.data_mut());
                store.data().inflight.kill_own();
                sweep_with(known_pids(store.data())).await;
                persist_meta(store.data(), "interrupted", None);
                return Err(anyhow!("interrupted by a signal"));
            }
        };
        // Sub-agents are children of this session: none survives it.
        if let Some(driver) = store.data().driver.clone() {
            driver.stop_all();
        }
        // A session never ends with a live command or job behind it, including the strays
        // that left their process group.
        stop_all_jobs(store.data_mut());
        store.data().inflight.kill_own();
        sweep_with(known_pids(store.data())).await;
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
