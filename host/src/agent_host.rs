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
    /// One spend ceiling for the whole tree: the root creates it, a sub-agent inherits the
    /// same `Arc` through `Parts`, and every model call in the tree charges it. This is what
    /// `meter.cost-micros` reports, so the model sees the tree's spend and not just its own.
    budget: std::sync::Arc<crate::budget::TreeBudget>,
    usage: Usage,
    /// Prompt tokens of the most recent call. `usage.input_tokens` is cumulative for cost;
    /// this is what the context window is measured against.
    last_input_tokens: u64,
    /// Background work of both kinds (shell commands and sub-agents). Process-local by
    /// design: a resumed session starts with an empty table, and an old id is an error.
    tasks: Option<std::sync::Arc<crate::tasks::Tasks>>,
    /// The human's write surface: one message per line, drained by `control.recv`.
    inbox: PathBuf,
    /// How far into the inbox this session has read.
    inbox_offset: u64,
    /// What this session actually ran, chained so the record cannot be edited in hindsight.
    /// Written by the host, not the model; see `crate::exec_log` for what that does and does
    /// not prove.
    exec_log: std::sync::Arc<crate::exec_log::ExecLog>,
    /// A file whose appearance asks the host to stop the command that is running.
    stop_file: PathBuf,
    /// Groups with a command in flight, so an interrupt can stop them too.
    inflight: Inflight,
    /// How deep this session sits in the sub-agent tree (0 = the session the user started).
    depth: u32,
    /// When this process started the session, for the elapsed-time footer.
    started: Instant,
    /// Totals from previous runs of the same session: a resume adds to them rather than
    /// resetting the session's record, and the start time never moves.
    carried: crate::sessions::Meta,
}

/// One background command. The host owns the process; the model owns what to do with it.
///
/// The directory the human's write surface lives in, under the session directory by default.
/// A deployment can move it out of the session entirely with `ORBIT_HUMAN_DIR`.
const HUMAN_DIR: &str = "human";

/// Candidate wrappers that put a command in its own user+PID namespace.
///
/// The model's commands otherwise share this process's PID namespace, so a broad
/// `pkill -f` can signal the runtime itself (the task text is in its argv). A nested
/// namespace hides this process from the command and kills whatever the command leaves
/// behind when it ends. Measured on AlmaLinux 9 + podman 5.8.2: +1.38 ms per command;
/// the Alpine image already carries the busybox applet, so it costs no package.
///
/// It closes **process visibility** only: the filesystem and the network stay shared.
/// Inside the namespace `id` reports `nobody` (the uid is unmapped there); the underlying
/// identity is still uid 1000, so files are owned as before.
const NAMESPACE_WRAPPERS: &[&[&str]] = &[
    &["busybox", "unshare", "-U", "-p", "-f", "--mount-proc"],
    &["unshare", "-U", "-p", "-f", "--mount-proc"],
];

/// The prefix for one command, or nothing when isolation is off or unavailable.
///
/// Probed once. A host that forbids nested namespaces (a hardened cluster policy, an
/// old kernel) must degrade to the shared namespace: a security improvement that can stop
/// a run is not one.
fn shell_prefix() -> &'static [&'static str] {
    static PREFIX: std::sync::OnceLock<Vec<&'static str>> = std::sync::OnceLock::new();
    PREFIX.get_or_init(|| {
        match std::env::var("ORBIT_ISOLATE_COMMANDS").as_deref() {
            Ok("0") | Ok("false") | Ok("off") => return Vec::new(),
            _ => {}
        }
        for candidate in NAMESPACE_WRAPPERS {
            let works = std::process::Command::new(candidate[0])
                .args(&candidate[1..])
                .arg("true")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .map(|status| status.success())
                .unwrap_or(false);
            if works {
                return candidate.to_vec();
            }
        }
        Vec::new()
    })
}

/// What `doctor` reports: whether a command can see this process.
pub fn command_isolation() -> &'static str {
    if shell_prefix().is_empty() {
        "shared PID namespace"
    } else {
        "own PID namespace"
    }
}

/// The command that runs `shell` in `workdir`, isolated when the host allows it.
///
/// The wrapper stays the process-group leader (`process_group(0)` is set by each caller),
/// so a deadline still kills the whole group, and the namespace's init dies with it.
fn shell_command(workdir: &Path, shell: &str) -> Command {
    let prefix = shell_prefix();
    let mut command = if prefix.is_empty() {
        Command::new("bash")
    } else {
        let mut wrapped = Command::new(prefix[0]);
        wrapped.args(&prefix[1..]).arg("bash");
        wrapped
    };
    command.arg("-lc").arg(shell).current_dir(workdir);
    command
}

/// Where the human writes: `inbox.jsonl`, one message per line, append-only.
///
/// This path is deliberately never handed to a model command. `$ORBIT_INBOX` used to name it,
/// which let a command append a line the host then read back as `[human] ...` — an instruction
/// from the model to itself wearing a person's voice. Now the reader knows the path and the
/// writer (the console or `orbitd say`) is told it out of band; a command only has to guess
/// it, and `ORBIT_HUMAN_DIR` plus the read-only mount (P0-3) takes even that away.
///
/// New sessions keep the inbox at `<session>/human/inbox.jsonl`; sessions that predate that
/// layout keep being drained from the legacy `<session>/inbox.jsonl`, so resuming an old
/// session loses nothing. `ORBIT_HUMAN_DIR` (absolute, or relative to the session) replaces
/// the location outright, with no legacy fallback: an operator who moves it means it.
fn session_inbox(session: &Path) -> PathBuf {
    if let Some(dir) = std::env::var_os("ORBIT_HUMAN_DIR") {
        let dir = PathBuf::from(dir);
        let dir = if dir.is_absolute() {
            dir
        } else {
            session.join(dir)
        };
        return dir.join("inbox.jsonl");
    }
    let isolated = session.join(HUMAN_DIR).join("inbox.jsonl");
    let legacy = session.join("inbox.jsonl");
    if isolated.exists() || !legacy.exists() {
        isolated
    } else {
        legacy
    }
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
/// True when the environment still carries the old switch. It no longer enables anything:
/// enabling a second model loop must be an explicit per-run argument, so that inheriting an
/// environment can never turn it on by accident.
pub fn stale_subagents_env() -> bool {
    std::env::var_os("ORBIT_SUBAGENTS").is_some()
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
        cached_tokens: carried.cached_tokens + state.usage.cached_tokens,
        cost_usd: carried.cost_usd + state.usage.cost_micros as f64 / 1_000_000.0,
        status: status.to_string(),
        summary: summary.map(|s| s.to_string()),
        started: carried.started.clone(),
        finished: if terminal {
            Some(crate::sessions::now_iso())
        } else {
            None
        },
        harness: carried.harness.clone(),
        component_sha256: carried.component_sha256.clone(),
    };
    // A sub-agent's record can be settled by a cancel on another thread while this write is
    // in flight; `write_agent_meta` serialises the two on the settlement lock and lets the
    // terminal state win, so a progress write cannot put "running" back after a cancel.
    crate::tasks::write_agent_meta(&state.session, &meta);
}

/// Charge a usage report. A gateway that reports the cost directly is trusted over our
/// own price table; otherwise tokens are priced from ORBIT_PRICE_*.
/// Progress goes to stderr so a person watching a long run sees it, and so `podman logs`
/// shows it too. `ORBIT_QUIET=1` turns it off; stdout stays reserved for the summary.
fn progress_enabled() -> bool {
    std::env::var_os("ORBIT_QUIET").is_none_or(|v| v.is_empty())
}

fn progress(line: &str) {
    if progress_enabled() {
        eprintln!("orbitd: {line}");
    }
}

/// `1234` -> `1.2k`, `524288` -> `524.3k`: the same shape the guest's footer uses.
fn fmt_tokens(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

/// One line for a command the model asked to run.
///
/// Whitespace is folded rather than cut at the first newline: a heredoc's first line is
/// "cat <<'EOF'", which tells a watcher nothing, while the folded form shows what is being
/// built. The line is bounded so a huge `python -c` cannot flood a terminal.
fn command_preview(shell: &str) -> String {
    let folded = shell.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut shown: String = folded.chars().take(120).collect();
    if folded.chars().count() > 120 {
        shown.push('…');
    }
    shown
}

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
    let mut command = shell_command(workdir, shell);
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    command_env(&mut command, session);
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

    let timeout_s = clamp_command_timeout(timeout_s);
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

/// Run a command in the background: its output goes straight to a log file, and the caller
/// gets the exit code plus whether *we* stopped it (deadline, a person's brake, or cancel).
#[allow(clippy::too_many_arguments)]
pub async fn run_shell_report(
    workdir: &Path,
    shell: &str,
    timeout_s: u32,
    inflight: &Inflight,
    session: &Path,
    log_abs: &Path,
    killed: &std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> Result<(u32, String, bool)> {
    let out = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_abs)
        .map_err(|e| anyhow!("opening the task log: {e}"))?;
    let err = out.try_clone().map_err(|e| anyhow!("{e}"))?;

    let mut command = shell_command(workdir, shell);
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::from(out))
        .stderr(std::process::Stdio::from(err))
        .kill_on_drop(true);
    command_env(&mut command, session);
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

    let mut stopped_by_us = false;
    let status = match tokio::time::timeout(
        std::time::Duration::from_secs(u64::from(timeout_s.max(1))),
        child.wait(),
    )
    .await
    {
        Ok(Ok(status)) => Some(status),
        Ok(Err(e)) => {
            if let Some(task) = stop_task.take() {
                task.abort();
            }
            return Err(anyhow!("the command failed to run: {e}"));
        }
        Err(_) => {
            // The deadline kills the group, not just the shell it spawned.
            if let Some(pgid) = pgid {
                signal_group(pgid, libc::SIGTERM);
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                signal_group(pgid, libc::SIGKILL);
            }
            let _ = tokio::time::timeout(std::time::Duration::from_secs(5), child.wait()).await;
            stopped_by_us = true;
            None
        }
    };
    if let Some(task) = stop_task.take() {
        task.abort();
    }
    if stop_flag
        .map(|flag| flag.load(std::sync::atomic::Ordering::Relaxed))
        .unwrap_or(false)
        || killed.load(std::sync::atomic::Ordering::Relaxed)
    {
        stopped_by_us = true;
    }
    let code = status.and_then(|s| s.code()).unwrap_or(124) as u32;
    Ok((code, String::new(), stopped_by_us))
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

/// Pin one command's environment to the model's own memory: its transcript and session
/// directory. Anything that names the human's write surface is removed rather than merely
/// left unset, so a deployment that exports `ORBIT_INBOX`/`ORBIT_HUMAN_DIR` for its writer
/// cannot leak them into a command: a command that could name the inbox could append a line
/// the host reads back as a person speaking.
fn command_env(command: &mut Command, session: &Path) {
    let (transcript, session_dir) = session_env(session);
    command
        .env("ORBIT_TRANSCRIPT", transcript)
        .env("ORBIT_SESSION_DIR", session_dir)
        .env_remove("ORBIT_INBOX")
        .env_remove("ORBIT_HUMAN_DIR");
    // A command is the model's own process, and the model must not be handed a credential
    // as an environment variable. In a gateway deployment this process has no key to leak,
    // but a development run passes the key straight to the host, and then `env` inside a
    // command would show it. The same-uid `/proc` read is the reason ADR 0003 moved the key
    // to a sidecar in the first place; this removes the one copy that is purely our doing.
    for secret in [
        "ORBIT_API_KEY",
        "ORBIT_GATEWAY_KEY_FILE",
        "ORBIT_PROVIDER_KEY",
        "ORBIT_PROVIDER_KEY_FILE",
    ] {
        command.env_remove(secret);
    }
}

/// An operator's ceiling on command timeouts, for harness comparisons and for deployments
/// that want a hard cap. Unset means the model's timeout stands; a smaller model-chosen
/// timeout is never raised.
pub(crate) fn clamp_command_timeout(timeout_s: u32) -> u32 {
    static CAP: std::sync::OnceLock<Option<u32>> = std::sync::OnceLock::new();
    match CAP.get_or_init(|| {
        std::env::var("ORBIT_MAX_COMMAND_TIMEOUT")
            .ok()
            .and_then(|v| v.parse::<u32>().ok())
            .filter(|v| *v > 0)
    }) {
        Some(cap) => timeout_s.min(*cap),
        None => timeout_s,
    }
}

async fn run_shell(
    workdir: &Path,
    shell: &str,
    timeout_s: u32,
    inflight: &Inflight,
    session: &Path,
) -> Result<(u32, String)> {
    let timeout_s = clamp_command_timeout(timeout_s);
    let mut command = shell_command(workdir, shell);
    command
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    command_env(&mut command, session);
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
        // Cost is the tree's, because that is the number the ceiling is measured against;
        // tokens stay this agent's, because they are what this agent's context is made of.
        usage.cost_micros = self.budget.spent_micros();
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
        let session = accessor.with(|mut access| access.data_mut().session.clone());
        async move {
            if std::env::var_os("ORBIT_DEBUG_INBOX").is_some() {
                eprintln!("orbitd: control.recv start timeout={timeout_s}s");
            }
            let deadline = Instant::now() + std::time::Duration::from_secs(timeout_s.max(1) as u64);
            loop {
                // Resolve the human's surface on every pass, not once at session start: a
                // tool that writes `<session>/human/inbox.jsonl` may create it while we are
                // already parked here, and a legacy inbox must stop being read the moment the
                // new one exists. Offsets belong to a file, so moving resets them.
                let inbox = session_inbox(&session);
                let mut offset = accessor.with(|mut access| {
                    let state = access.data_mut();
                    if state.inbox != inbox {
                        state.inbox = inbox.clone();
                        state.inbox_offset = 0;
                    }
                    state.inbox_offset
                });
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

fn known_pids(state: &HostState) -> std::collections::HashSet<i32> {
    // Every group in the tree registers as tasks start, so a sibling's command is owned too.
    let mut known: std::collections::HashSet<i32> =
        state.inflight.known_tree().into_iter().collect();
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

impl bindings::freeorbit::agent::tasks::Host for HostState {}

impl bindings::freeorbit::agent::tasks::HostWithStore<HostState> for HasSelf<HostState> {
    fn spawn(
        accessor: &Accessor<HostState, Self>,
        kind: bindings::freeorbit::agent::tasks::TaskKind,
        spec: String,
        timeout_s: Option<u32>,
        workdir: Option<String>,
        harness: Option<String>,
    ) -> impl std::future::Future<
        Output = Result<bindings::freeorbit::agent::tasks::Task, String>,
    > + Send {
        let outcome = accessor.with(|mut access| {
            let state = access.data_mut();
            let Some(tasks) = state.tasks.clone() else {
                return Err("this session has no task table".to_string());
            };
            match kind {
                bindings::freeorbit::agent::tasks::TaskKind::Shell => {
                    if harness.is_some() {
                        return Err(
                            "a shell task has no harness of its own; drop the field".to_string()
                        );
                    }
                    let spawned = tasks.spawn_shell(
                        spec.clone(),
                        timeout_s.unwrap_or(120),
                        state.session.clone(),
                        state.workdir.clone(),
                    );
                    if spawned.is_ok() {
                        state.exec_log.record(&crate::exec_log::Entry {
                            kind: "background",
                            shell: spec,
                            workdir: state.workdir.display().to_string(),
                            exit: None,
                            duration_ms: 0,
                            truncated: false,
                            stopped_early: false,
                        });
                    }
                    spawned
                }
                bindings::freeorbit::agent::tasks::TaskKind::Agent => {
                    if !state.settings.subagents {
                        // Keep the switch's name out of the transcript: the model cannot set
                        // it, and an operator reads it from `doctor` instead.
                        return Err(
                            "sub-agents are not available in this session".to_string()
                        );
                    }
                    let depth = state.depth;
                    let parent_workdir = state.workdir.clone();
                    let session_id = state.session_id.clone();
                    let Some(harness) = harness else {
                        return Err(
                            "an agent task needs a \"harness\" naming one of the loops this run offers"
                                .to_string(),
                        );
                    };
                    tasks.spawn_agent(spec, workdir, depth, parent_workdir, session_id, harness)
                }
            }
        });
        async move { outcome }
    }

    fn poll(
        accessor: &Accessor<HostState, Self>,
        id: u32,
    ) -> impl std::future::Future<
        Output = Result<bindings::freeorbit::agent::tasks::TaskState, String>,
    > + Send {
        let outcome = accessor.with(|mut access| match access.data_mut().tasks.clone() {
            None => Err("this session has no task table".to_string()),
            Some(tasks) => tasks.state(id),
        });
        async move { outcome }
    }

    fn wait(
        accessor: &Accessor<HostState, Self>,
        id: u32,
        timeout_s: u32,
    ) -> impl std::future::Future<
        Output = Result<bindings::freeorbit::agent::tasks::TaskState, String>,
    > + Send {
        let tasks = accessor.with(|mut access| access.data_mut().tasks.clone());
        async move {
            match tasks {
                None => Err("this session has no task table".to_string()),
                Some(tasks) => tasks.wait(id, timeout_s).await,
            }
        }
    }

    fn cancel(
        accessor: &Accessor<HostState, Self>,
        id: u32,
    ) -> impl std::future::Future<
        Output = Result<bindings::freeorbit::agent::tasks::TaskState, String>,
    > + Send {
        let outcome = accessor.with(|mut access| match access.data_mut().tasks.clone() {
            None => Err("this session has no task table".to_string()),
            Some(tasks) => tasks.cancel(id),
        });
        async move { outcome }
    }

    fn all(
        accessor: &Accessor<HostState, Self>,
    ) -> impl std::future::Future<Output = Vec<bindings::freeorbit::agent::tasks::Task>> + Send {
        let tasks = accessor.with(|mut access| match access.data_mut().tasks.clone() {
            None => Vec::new(),
            Some(tasks) => tasks.all(),
        });
        async move { tasks }
    }
}

impl bindings::freeorbit::agent::executor::HostWithStore<HostState> for HasSelf<HostState> {
    fn execute(
        accessor: &Accessor<HostState, Self>,
        shell: String,
        timeout_s: u32,
    ) -> impl std::future::Future<Output = Result<ExecResult, String>> + Send {
        let (workdir, session, inflight, exec_log) = accessor.with(|mut access| {
            let state = access.data_mut();
            (
                state.workdir.clone(),
                state.session.clone(),
                state.inflight.clone(),
                state.exec_log.clone(),
            )
        });
        async move {
            let log_dir = session.join("log");
            let _ = fs::create_dir_all(&log_dir);
            progress(&format!("$ {}", command_preview(&shell)));
            let started = std::time::Instant::now();
            let (code, output) = run_shell(&workdir, &shell, timeout_s, &inflight, &session)
                .await
                .map_err(|e| e.to_string())?;
            exec_log.record(&crate::exec_log::Entry {
                kind: "exec",
                shell: shell.clone(),
                workdir: workdir.display().to_string(),
                exit: Some(code as i32),
                duration_ms: started.elapsed().as_millis() as u64,
                truncated: false,
                stopped_early: false,
            });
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
        let (workdir, session, inflight, exec_log) = accessor.with(|mut access| {
            let state = access.data_mut();
            (
                state.workdir.clone(),
                state.session.clone(),
                state.inflight.clone(),
                state.exec_log.clone(),
            )
        });
        async move {
            progress(&format!(
                "$ {}   (stop when the output contains {:?})",
                command_preview(&shell),
                stop_on
            ));
            let started = std::time::Instant::now();
            let (code, output, stopped_early) =
                run_shell_watch(&workdir, &shell, timeout_s, &stop_on, &inflight, &session)
                    .await
                    .map_err(|e| e.to_string())?;
            exec_log.record(&crate::exec_log::Entry {
                kind: "exec",
                shell: shell.clone(),
                workdir: workdir.display().to_string(),
                exit: Some(code as i32),
                duration_ms: started.elapsed().as_millis() as u64,
                truncated: false,
                stopped_early,
            });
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
        let (workdir, session, inflight, exec_log) = accessor.with(|mut access| {
            let state = access.data_mut();
            (
                state.workdir.clone(),
                state.session.clone(),
                state.inflight.clone(),
                state.exec_log.clone(),
            )
        });
        async move {
            let n = commands.len();
            for command in &commands {
                progress(&format!(
                    "$ {}   ({n} commands, concurrent)",
                    command_preview(&command.shell)
                ));
            }
            let session_for_log = session.clone();
            let mut set = tokio::task::JoinSet::new();
            for (i, command) in commands.into_iter().enumerate() {
                let workdir = workdir.clone();
                let inflight = inflight.clone();
                let session = session.clone();
                let exec_log = exec_log.clone();
                set.spawn(async move {
                    let started = std::time::Instant::now();
                    let result = run_shell(&workdir, &command.shell, command.timeout_s, &inflight, &session)
                        .await
                        .map(|(code, output)| {
                            exec_log.record(&crate::exec_log::Entry {
                                kind: "batch",
                                shell: command.shell.clone(),
                                workdir: workdir.display().to_string(),
                                exit: Some(code as i32),
                                duration_ms: started.elapsed().as_millis() as u64,
                                truncated: false,
                                stopped_early: false,
                            });
                            ExecResult {
                            exit_code: code,
                            output,
                            stopped_early: false,
                            }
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
        let (mock_line, mock_usage, budget) = accessor.with(|mut access| {
            let state = access.data_mut();
            let task = state.task.clone();
            let line = match &mut state.mock {
                Some(script) => script.next_for(&task),
                None => None,
            };
            (line, state.mock_usage, state.budget.clone())
        });
        async move {
            // The host enforces the ceiling, and it is the tree's ceiling: a sub-agent that
            // spends here spends the same budget its parent is counting against.
            if budget.exhausted() {
                return Err(format!(
                    "stopped: spend {} reached the budget {}",
                    budget.spent_micros(),
                    budget.limit_micros()
                ));
            }
            if let Some(line) = mock_line {
                let reply = mock_reply(&line);
                accessor.with(|mut access| {
                    let state = access.data_mut();
                    state.turns += 1;
                    let before = state.usage.cost_micros;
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
                    state.budget.charge(state.usage.cost_micros - before);
                    persist_meta(state, "running", None);
                    progress(&format!(
                        "turn {} · ctx {}/{} · {} in / {} out · ${:.4}",
                        state.turns,
                        fmt_tokens(state.last_input_tokens),
                        fmt_tokens(state.settings.context_limit as u64),
                        fmt_tokens(state.usage.input_tokens),
                        fmt_tokens(state.usage.output_tokens),
                        state.usage.cost_micros as f64 / 1_000_000.0
                    ));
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
                let before = state.usage.cost_micros;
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
                // The billed cost, added to the tree's counter, not just this agent's.
                state.budget.charge(state.usage.cost_micros - before);
                persist_meta(state, "running", None);
                progress(&format!(
                    "turn {} · ctx {}/{} · {} in / {} out · ${:.4}",
                    state.turns,
                    fmt_tokens(state.last_input_tokens),
                    fmt_tokens(state.settings.context_limit as u64),
                    fmt_tokens(state.usage.input_tokens),
                    fmt_tokens(state.usage.output_tokens),
                    state.usage.cost_micros as f64 / 1_000_000.0
                ));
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

/// The settings one agent runs under. A sub-agent inherits the run's choices, not the
/// parent's spend: the ceiling is shared through `TreeBudget`, everything else is per agent.
fn settings_for(allow_subagents: bool, harnesses: &[AgentHarness]) -> Settings {
    Settings {
        max_turns: std::env::var("ORBIT_MAX_TURNS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(40),
        // Prefer the model's own window, so a 32k model is not budgeted as 128k.
        context_limit: crate::llm::resolve_context_limit() as u32,
        subagents: allow_subagents,
        max_cost_micros: std::env::var("ORBIT_MAX_COST")
            .ok()
            .and_then(|v| v.parse::<f64>().ok())
            .map(|usd| (usd * 1_000_000.0).round() as u64)
            .unwrap_or(0),
        harnesses: harnesses
            .iter()
            .map(|h| bindings::freeorbit::agent::config::Harness {
                name: h.name.clone(),
                hint: h.hint.clone(),
            })
            .collect(),
    }
}

#[allow(clippy::too_many_arguments)]
fn state_for(
    session: PathBuf,
    session_id: String,
    task: String,
    settings: Settings,
    budget: std::sync::Arc<crate::budget::TreeBudget>,
    carried: crate::sessions::Meta,
) -> HostState {
    let inbox = session_inbox(&session);
    let stop_file = session_stop(&session);
    let exec_log = std::sync::Arc::new(crate::exec_log::ExecLog::for_session(&session));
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
        settings,
        budget,
        usage: Usage {
            input_tokens: 0,
            output_tokens: 0,
            cached_tokens: 0,
            cost_micros: 0,
            elapsed_ms: 0,
            last_input_tokens: 0,
        },
        last_input_tokens: 0,
        tasks: None,
        inbox,
        inbox_offset: 0,
        exec_log,
        stop_file,
        inflight: Inflight::default(),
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
    parts: std::sync::Arc<crate::tasks::Parts>,
    tasks: std::sync::Arc<crate::tasks::Tasks>,
    task: String,
    session: String,
    id: u32,
    inflight: Inflight,
    depth: u32,
    workdir: Option<PathBuf>,
    harness: String,
) -> Result<String, String> {
    let component = parts.components.get(&harness).cloned().ok_or_else(|| {
        format!("unknown harness \"{harness}\"; this run does not load it")
    })?;
    let dir = PathBuf::from(&session);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    // Read the record next to the transcript, not by id: with a relative `ORBIT_HOME` the
    // session path is relative and an id lookup would miss the record `spawn_agent` wrote.
    let carried = crate::tasks::meta_at(&dir)
        .unwrap_or_else(|| crate::sessions::Meta::new(&session, &task));
    let sha256 = parts
        .harnesses
        .iter()
        .find(|h| h.name == harness)
        .map(|h| h.sha256.clone())
        .unwrap_or_default();
    let mut carried = carried;
    carried.harness = Some(harness.clone());
    carried.component_sha256 = Some(sha256);
    let mut state = state_for(
        dir,
        session.clone(),
        task.clone(),
        settings_for(parts.allow_subagents, &parts.harnesses),
        parts.budget.clone(),
        carried,
    );
    // The caller resolved the path already (relative paths are relative to the parent's
    // directory, so "work/a" means the same thing to whichever agent reads it).
    if let Some(dir) = workdir {
        state.workdir = dir;
    }
    state.depth = depth;
    // The child's own tasks table, so its commands and its own sub-agents are accounted for.
    state.tasks = Some(crate::tasks::Tasks::new(parts.clone(), state.session.clone()));
    // The tree shares one registry, so the parent's reaper recognises this child's commands.
    state.inflight = inflight;
    let mut store = Store::new(&parts.engine, state);
    // A cancel can arrive before this runner takes its first step. Writing "running" then
    // would overwrite the cancellation that was just recorded and leave the child's own
    // meta.json claiming work that is over.
    if tasks.was_killed(id) {
        persist_meta(store.data(), "cancelled", None);
        return Err("cancelled before the sub-agent started".to_string());
    }
    persist_meta(store.data(), "running", None);

    let instance = bindings::OrbitAgent::instantiate_async(&mut store, &component, &parts.linker)
        .await
        .map_err(|e| format!("instantiating sub-agent {id} on the \"{harness}\" harness: {e}"))?;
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
    if let Some(t) = store.data().tasks.clone() {
        t.stop_all();
    }
    store.data().inflight.kill_own();
    match &result {
        Ok(summary) => persist_meta(store.data(), "done", Some(summary)),
        Err(reason) => persist_meta(store.data(), "failed", Some(reason)),
    }
    result
}

/// `sha256` of the component file, as the doctor prints it and as an operator can pin it.
pub fn component_sha256(path: &Path) -> Result<String, std::io::Error> {
    use sha2::{Digest, Sha256};
    let bytes = fs::read(path)?;
    let mut h = Sha256::new();
    h.update(&bytes);
    Ok(format!("{:x}", h.finalize()))
}

/// Refuse to run a brain that is not the one the operator pinned.
///
/// The component is the part of this system that decides everything, so "which bytes am I
/// running" deserves an answer before the first token is spent. Unset means "accept what is
/// there" (the local loop and the tests need that); set means the file must match.
fn verify_component(path: &Path) -> Result<()> {
    let expected = match std::env::var("ORBIT_AGENT_SHA256") {
        Ok(value) if !value.trim().is_empty() => value.trim().to_ascii_lowercase(),
        _ => return Ok(()),
    };
    let actual = component_sha256(path)
        .map_err(|e| anyhow!("reading the agent component at {}: {e}", path.display()))?;
    if actual != expected {
        anyhow::bail!(
            "the agent component does not match ORBIT_AGENT_SHA256\n  expected {expected}\n  actual   {actual}\n  file     {}\nRefusing to run a brain that is not the pinned one.",
            path.display()
        );
    }
    Ok(())
}

pub struct Runtime {
    engine: Engine,
    /// The run's own loop, kept for the pin and for `version`/`prompt`.
    component: Component,
    /// Every loop the model may name, by that name. Always contains the run's own.
    components: std::sync::Arc<std::collections::HashMap<String, Component>>,
    /// The digest of the run's own component.
    component_sha256: String,
    /// The name the run's own component is offered under (`minimal` unless renamed).
    default_harness: String,
    /// The same set in the order the operator listed it, with the hint the model reads.
    harnesses: Vec<AgentHarness>,
    linker: Linker<HostState>,
    /// Whether this process may start sub-agents. Per run, never from the environment.
    allow_subagents: bool,
}

/// The name of the loop the run starts with, and the only one that always exists. An
/// operator may rename it with `ORBIT_HARNESS_NAME` when the component they start with is not
/// the minimal harness (the experiment runner does this for the `plan` arm).
pub const DEFAULT_HARNESS: &str = "minimal";

fn default_harness_name() -> Result<String> {
    let name = std::env::var("ORBIT_HARNESS_NAME").unwrap_or_else(|_| DEFAULT_HARNESS.to_string());
    let name = name.trim().to_string();
    if name.is_empty() {
        return Err(anyhow!("ORBIT_HARNESS_NAME is empty"));
    }
    if name.contains(',') || name.contains('=') {
        return Err(anyhow!(
            "ORBIT_HARNESS_NAME must not contain ',' or '=' (got {name:?})"
        ));
    }
    Ok(name)
}

/// What a harness is called and what the model is told about it.
#[derive(Debug, Clone)]
pub struct AgentHarness {
    pub name: String,
    pub hint: String,
    /// The digest of the component bytes this name loads. Recorded in every session it runs
    /// and printed by `doctor`, so "which loop ran this" has an answer with a hash in it.
    pub sha256: String,
}

/// One line the model reads before choosing a loop. It describes the loop, not a workflow
/// the model must follow; a harness with no table entry still loads, with a generic hint.
fn harness_hint(name: &str) -> &'static str {
    match name {
        "minimal" => "one action per turn; nothing is decided for you beyond the protocol",
        "plan" => "plans a short sequence first, then executes and checks it step by step",
        _ => "a model loop this run provides; its hint is not known to the runtime",
    }
}

/// Parse `ORBIT_HARNESSES` and load every named component.
///
/// Format: `name=path` entries separated by commas; a bare path keeps the default name.
/// The run's own component is always `minimal` and needs no entry. A malformed list is a
/// startup error: a run that silently had one loop fewer would be a lie about what it is.
fn load_harnesses(
    engine: &Engine,
    default_path: &Path,
    default_name: &str,
) -> Result<(
    std::collections::HashMap<String, Component>,
    Vec<AgentHarness>,
)> {
    let mut specs: Vec<(String, std::path::PathBuf)> =
        vec![(default_name.to_string(), default_path.to_path_buf())];
    if let Some(raw) = std::env::var_os("ORBIT_HARNESSES") {
        for entry in raw.to_string_lossy().split(',').map(str::trim).filter(|e| !e.is_empty()) {
            let (name, path) = match entry.split_once('=') {
                Some((name, path)) => (name.trim().to_string(), std::path::PathBuf::from(path.trim())),
                None => (default_name.to_string(), std::path::PathBuf::from(entry)),
            };
            if name.is_empty() {
                return Err(anyhow!("ORBIT_HARNESSES has an entry with no name: {entry}"));
            }
            if path.as_os_str().is_empty() {
                return Err(anyhow!("ORBIT_HARNESSES names {name} with no path"));
            }
            if specs.iter().any(|(known, _)| *known == name) {
                return Err(anyhow!("ORBIT_HARNESSES names {name} twice"));
            }
            specs.push((name, path));
        }
    }
    let mut components = std::collections::HashMap::new();
    let mut listed = Vec::new();
    for (name, path) in specs {
        let component = Component::from_file(engine, &path).map_err(|e| {
            anyhow!("loading the \"{name}\" harness at {}: {e}", path.display())
        })?;
        let sha256 = component_sha256(&path)
            .map_err(|e| anyhow!("hashing the \"{name}\" harness at {}: {e}", path.display()))?;
        listed.push(AgentHarness {
            name: name.clone(),
            hint: harness_hint(&name).to_string(),
            sha256,
        });
        components.insert(name, component);
    }
    Ok((components, listed))
}

impl Runtime {
    pub fn new(component_path: &Path, allow_subagents: bool) -> Result<Self> {
        // Own the whole descendant tree: orphans come to us, and a sweep can find strays.
        crate::reaper::become_subreaper();
        verify_component(component_path)?;
        let engine = engine()?;
        let component = Component::from_file(&engine, component_path).map_err(|e| {
            anyhow!("loading the agent component at {}: {e}", component_path.display())
        })?;
        let default_harness = default_harness_name()?;
        let component_sha256 = component_sha256(component_path)
            .map_err(|e| anyhow!("hashing the agent component: {e}"))?;
        let (components, harnesses) = load_harnesses(&engine, component_path, &default_harness)?;
        let mut linker: Linker<HostState> = Linker::new(&engine);
        bindings::OrbitAgent::add_to_linker::<_, HasSelf<HostState>>(&mut linker, |s: &mut HostState| s)?;
        Ok(Self {
            engine,
            component,
            components: std::sync::Arc::new(components),
            component_sha256,
            default_harness,
            harnesses,
            linker,
            allow_subagents,
        })
    }

    /// The name the run's own component is offered under.
    pub fn default_harness(&self) -> &str {
        &self.default_harness
    }

    /// The harness names this run offers, in the order the operator listed them.
    pub fn harness_names(&self) -> Vec<String> {
        self.harnesses.iter().map(|h| h.name.clone()).collect()
    }

    /// The model-facing prompt, from the component (no second artifact needed).
    pub async fn prompt(&self) -> Result<String> {
        let mut store = Store::new(
            &self.engine,
            state_for(
                PathBuf::new(),
                "prompt".into(),
                "prompt".into(),
                settings_for(self.allow_subagents, &self.harnesses),
                crate::budget::TreeBudget::unlimited(),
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
                settings_for(self.allow_subagents, &self.harnesses),
                crate::budget::TreeBudget::unlimited(),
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
        // Which loop approached this session, and which bytes that was: the record answers
        // both, and a resume records the loop it was resumed with.
        carried.harness = Some(self.default_harness.clone());
        carried.component_sha256 = Some(self.component_sha256.clone());
        let settings = settings_for(self.allow_subagents, &self.harnesses);
        // What earlier runs of this session already spent counts against the same ceiling:
        // a restart must not refresh a budget.
        let budget = crate::budget::TreeBudget::resumed(
            settings.max_cost_micros,
            (carried.cost_usd * 1_000_000.0).round() as u64,
        );
        let mut store = Store::new(
            &self.engine,
            state_for(
                dir.clone(),
                session_id.clone(),
                task.clone(),
                settings,
                budget.clone(),
                carried,
            ),
        );
        // One task table per session, and one agent driver thread for its whole tree.
        let tree_inflight = store.data().inflight.clone();
        store.data_mut().tasks = Some(crate::tasks::Tasks::new(
            std::sync::Arc::new(crate::tasks::Parts {
                engine: self.engine.clone(),
                components: self.components.clone(),
                harnesses: self.harnesses.clone(),
                linker: self.linker.clone(),
                inflight: tree_inflight,
                allow_subagents: self.allow_subagents,
                budget: budget.clone(),
            }),
            dir.clone(),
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
                if let Some(t) = store.data().tasks.clone() {
                    t.stop_all();
                }
                store.data().inflight.kill_own();
                sweep_with(known_pids(store.data())).await;
                persist_meta(store.data(), "interrupted", None);
                return Err(anyhow!("interrupted by a signal"));
            }
        };
        // A session never ends with a live task behind it — command or sub-agent — including
        // the strays that left their process group.
        if let Some(t) = store.data().tasks.clone() {
            t.stop_all();
        }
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
