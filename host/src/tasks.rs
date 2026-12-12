//! Background work: shell commands and sub-agents behind one lifecycle.
//!
//! A shell task and a sub-agent task differ in what runs and in what it costs — a process
//! group versus a whole model loop — but the lifecycle is identical: spawn a handle, poll,
//! wait, cancel, list. Keeping two copies of that lifecycle (as `jobs` and `subagents` once
//! did) duplicated every constraint and every bug, including a stale-signal family that had to
//! be fixed twice. There is one table now, and `Task::kind` carries the difference.
//!
//! **Where sub-agents run.** wasmtime refuses to recurse into `run_concurrent`, and the guard
//! is thread-local, so an agent task cannot be driven from inside a parent's event loop. Agent
//! tasks go to one driver thread per session tree; shell tasks run on the host's runtime. Both
//! end up as an ordinary `JoinHandle`, which is what lets cancel be a single code path.

use std::collections::{HashMap, HashSet};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use wasmtime::component::{Component, Linker};
use wasmtime::Engine;

use crate::agent_host::{run_shell_report, run_subagent, HostState, Inflight};

use crate::agent_host::bindings::freeorbit::agent::tasks as abi;

fn env_usize(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// Total running tasks. A shell task is cheap; the agent cap below is what really bites.
fn max_tasks() -> usize {
    env_usize("ORBIT_MAX_TASKS", 8)
}

fn max_agents() -> usize {
    env_usize("ORBIT_MAX_SUBAGENTS", 4)
}

fn max_depth() -> u32 {
    env_usize("ORBIT_MAX_SUBAGENT_DEPTH", 2) as u32
}

/// How many finished records stay addressable: in the live table, and after a resume.
const KEEP: usize = 16;

/// Where agent tasks are instantiated from.
pub struct Parts {
    pub engine: Engine,
    /// The agent loops this run may load, by the name the model uses. `minimal` is always
    /// present: it is the component the run was started with.
    pub components: std::sync::Arc<std::collections::HashMap<String, Component>>,
    /// The same set as the model sees, in order, so a sub-agent offers the same choices.
    pub harnesses: Vec<crate::agent_host::AgentHarness>,
    pub linker: Linker<HostState>,
    /// One in-flight registry for the whole tree: a sub-agent's command must not look like a
    /// stray to its parent's reaper, which would kill it mid-run.
    pub inflight: Inflight,
    /// A sub-agent may start its own sub-agents only if the run allowed them; depth caps
    /// bound it further.
    pub allow_subagents: bool,
    /// One spend ceiling for the whole tree. Every agent in it charges this counter, so a
    /// child cannot spend a budget its parent has already used (see `crate::budget`).
    pub budget: std::sync::Arc<crate::budget::TreeBudget>,
}

struct Entry {
    kind: abi::TaskKind,
    state: abi::TaskState,
    /// Log path (shell) or session directory (agent), relative to the parent session.
    at: String,
    /// Absolute session directory, for recording a cancelled agent.
    session: Option<PathBuf>,
    /// How to abort the runner. An `AbortHandle` can be stored while someone else awaits the
    /// task, which is exactly what cancel needs.
    handle: Option<tokio::task::AbortHandle>,
    /// Set when a cancel asked for this to stop, so a runner that notices can report
    /// `cancelled` rather than `done`.
    killed: Arc<AtomicBool>,
    /// This task's own process groups (plus the tree's, for stray detection).
    inflight: Inflight,
    depth: u32,
    /// Which agent loop runs it; empty for a shell task.
    harness: String,
}

struct Table {
    next: AtomicU32,
    entries: Mutex<HashMap<u32, Entry>>,
}

struct AgentJob {
    id: u32,
    task: String,
    session: String,
    harness: String,
    workdir: Option<String>,
    parent_workdir: PathBuf,
    depth: u32,
    inflight: Inflight,
}

/// One table per session; it owns that session's tasks.
pub struct Tasks {
    table: Arc<Table>,
    parts: Arc<Parts>,
    agent_tx: tokio::sync::mpsc::UnboundedSender<AgentJob>,
    /// The receiver until the driver thread takes it. A session that never spawns an agent
    /// task must not pay for a thread: the bounded-pool property depends on that.
    agent_rx: Mutex<Option<tokio::sync::mpsc::UnboundedReceiver<AgentJob>>>,
    /// Wakes `wait`ers when a task ends, so waiting is an event rather than a 20 ms poll.
    notify: Arc<tokio::sync::Notify>,
    /// Append-only record of what each task did: `log/tasks/index.jsonl` in the session.
    /// This is what makes a task's outcome a fact after a restart, not a lost handle.
    ledger: PathBuf,
}

impl Tasks {
    /// A fresh table for one session, seeded with the records of its earlier runs.
    pub fn new(parts: Arc<Parts>, session: PathBuf) -> Arc<Self> {
        let (agent_tx, agent_rx) = tokio::sync::mpsc::unbounded_channel::<AgentJob>();
        let table = Arc::new(Table {
            next: AtomicU32::new(1),
            entries: Mutex::new(HashMap::new()),
        });
        let tasks = Arc::new(Self {
            table,
            parts,
            agent_tx,
            agent_rx: Mutex::new(Some(agent_rx)),
            notify: Arc::new(tokio::sync::Notify::new()),
            ledger: session.join("log/tasks/index.jsonl"),
        });
        tasks.replay();
        tasks
    }

    /// Rebuild the terminal records an earlier run of this session left behind.
    ///
    /// A record whose start has no end means the process stopped while that task was still
    /// running — the honest answer is "unfinished", not "unknown", because the model did ask
    /// for it and the log file may still hold its output.
    fn replay(&self) {
        let Ok(text) = std::fs::read_to_string(&self.ledger) else {
            return;
        };
        let mut entries: HashMap<u32, Entry> = HashMap::new();
        let mut highest = 0u32;
        for line in text.lines().filter(|l| !l.trim().is_empty()) {
            let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
                continue; // a torn last line from a crash is not a reason to lose the rest
            };
            let Some(id) = value["id"].as_u64().map(|v| v as u32) else {
                continue;
            };
            highest = highest.max(id);
            match value["event"].as_str() {
                Some("start") => {
                    entries.insert(
                        id,
                        Entry {
                            kind: kind_from_str(value["kind"].as_str().unwrap_or("shell")),
                            state: abi::TaskState::Running,
                            at: value["at"].as_str().unwrap_or("").to_string(),
                            session: None,
                            handle: None,
                            killed: Arc::new(AtomicBool::new(true)),
                            inflight: self.parts.inflight.child_of(),
                            depth: 0,
                            harness: value["harness"].as_str().unwrap_or("").to_string(),
                        },
                    );
                }
                Some("end") => {
                    let state = state_from_json(&value);
                    match entries.get_mut(&id) {
                        Some(entry) => entry.state = state,
                        None => {
                            entries.insert(
                                id,
                                Entry {
                                    kind: kind_from_str(value["kind"].as_str().unwrap_or("shell")),
                                    state,
                                    at: value["at"].as_str().unwrap_or("").to_string(),
                                    session: None,
                                    handle: None,
                                    killed: Arc::new(AtomicBool::new(true)),
                                    inflight: self.parts.inflight.child_of(),
                                    depth: 0,
                                    harness: value["harness"].as_str().unwrap_or("").to_string(),
                                },
                            );
                        }
                    }
                }
                _ => {}
            }
        }
        // Anything still mid-flight was cut off by the process ending.
        for entry in entries.values_mut() {
            if is_terminal(&entry.state) {
                continue;
            }
            entry.state = abi::TaskState::Failed(
                "the session process stopped before this task finished".to_string(),
            );
            // A sub-agent's own meta.json is the file a person reads when asking what that
            // agent was doing. Leave it saying "running" and the answer is a lie too.
            if matches!(entry.kind, abi::TaskKind::Agent) {
                if let Some(root) = self.session_root() {
                    record_agent_meta(&root.join(&entry.at), &entry.state.clone());
                }
            }
        }
        // Keep the most recent records only, exactly like the live table does.
        if entries.len() > KEEP {
            let mut ids: Vec<u32> = entries.keys().copied().collect();
            ids.sort_unstable();
            for id in ids.into_iter().take(entries.len() - KEEP) {
                entries.remove(&id);
            }
        }
        if let Ok(mut guard) = self.table.entries.lock() {
            for (id, entry) in entries {
                guard.insert(id, entry);
            }
        }
        self.table.next.store(highest.saturating_add(1).max(1), Ordering::Relaxed);
    }

    /// The session directory the ledger belongs to (`<session>/log/tasks/index.jsonl`).
    fn session_root(&self) -> Option<PathBuf> {
        Some(
            self.ledger
                .parent()?
                .parent()?
                .parent()?
                .to_path_buf(),
        )
    }

    /// Append one ledger line. Best effort: a task's result must not be lost because the
    /// disk is full, but it must also not fail the task because of it.
    fn record(&self, value: serde_json::Value) {
        if let Some(dir) = self.ledger.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let Ok(mut file) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.ledger)
        else {
            return;
        };
        let _ = writeln!(file, "{value}");
    }

    fn record_start(&self, id: u32, kind: &abi::TaskKind, at: &str, harness: &str) {
        let mut value = serde_json::json!({
            "id": id,
            "event": "start",
            "kind": kind_str(kind),
            "at": at,
        });
        if !harness.is_empty() {
            if let serde_json::Value::Object(fields) = &mut value {
                fields.insert("harness".to_string(), serde_json::json!(harness));
            }
        }
        self.record(value);
    }

    fn record_end(&self, id: u32, kind: &abi::TaskKind, at: &str, state: &abi::TaskState) {
        let mut value = serde_json::json!({
            "id": id,
            "event": "end",
            "kind": kind_str(kind),
            "at": at,
        });
        if let serde_json::Value::Object(fields) = state_json(state) {
            for (k, v) in fields {
                value[k] = v;
            }
        }
        self.record(value);
    }

    /// Start the driver thread on first use.
    ///
    /// Creating it per session instead cost a thread per library session and broke the one
    /// property the async ABI is here for (`many_sessions_share_one_bounded_thread_pool`).
    fn ensure_driver(self: &Arc<Self>) {
        let Some(mut rx) = self
            .agent_rx
            .lock()
            .ok()
            .and_then(|mut slot| slot.take())
        else {
            return; // already running
        };
        let driver = self.clone();
        let spawned = std::thread::Builder::new()
            .name("orbit-agents".to_string())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(e) => {
                        eprintln!("orbitd: cannot start the agent driver: {e}");
                        return;
                    }
                };
                rt.block_on(async move {
                    while let Some(job) = rx.recv().await {
                        driver.clone().run_agent(job).await;
                    }
                });
            });
        if let Err(e) = spawned {
            eprintln!("orbitd: cannot start the agent driver thread: {e}");
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<u32, Entry>> {
        self.table.entries.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn running(&self, only_agents: bool) -> usize {
        self.lock()
            .values()
            .filter(|e| !is_terminal(&e.state))
            .filter(|e| !only_agents || matches!(e.kind, abi::TaskKind::Agent))
            .count()
    }

    /// Start a shell command in the background. `run_shell_report` already enforces the
    /// deadline and kills the process group, so there is no second timer to keep in step.
    pub fn spawn_shell(
        self: &Arc<Self>,
        shell: String,
        timeout_s: u32,
        session: PathBuf,
        workdir: PathBuf,
    ) -> Result<abi::Task, String> {
        self.check_capacity(false)?;
        let timeout_s = crate::agent_host::clamp_command_timeout(timeout_s);
        let id = self.table.next.fetch_add(1, Ordering::Relaxed);
        let log_dir = session.join("log/tasks");
        std::fs::create_dir_all(&log_dir).map_err(|e| e.to_string())?;
        let log_abs = log_dir.join(format!("{id}.out"));
        let at = format!("log/tasks/{id}.out");
        let killed = Arc::new(AtomicBool::new(false));

        let tasks = self.clone();
        let inflight = self.parts.inflight.child_of();
        let inflight_for_run = inflight.clone();
        let killed_for_run = killed.clone();
        let shell_for_run = shell.clone();
        let at_for_run = at.clone();

        // The entry exists before the runner does. A command that finishes in a millisecond
        // cannot then finish into a table that has no entry for it, which would leave it
        // "running" forever and permanently consume a slot.
        let task = abi::Task {
            id,
            kind: abi::TaskKind::Shell,
            state: abi::TaskState::Running,
            at: at.clone(),
        };
        self.lock().insert(
            id,
            Entry {
                kind: abi::TaskKind::Shell,
                state: abi::TaskState::Running,
                at: at.clone(),
                session: None,
                handle: None,
                killed: killed.clone(),
                inflight,
                depth: 0,
                harness: String::new(),
            },
        );
        self.record_start(id, &abi::TaskKind::Shell, &at, "");

        let guard = FinishGuard::new(tasks, id, killed, None);
        let runner = tokio::spawn(async move {
            let guard = guard;
            let state = match run_shell_report(
                &workdir,
                &shell_for_run,
                timeout_s,
                &inflight_for_run,
                &session,
                &log_abs,
                &killed_for_run,
            )
            .await
            {
                Ok((code, _output, stopped_by_us)) => {
                    if stopped_by_us {
                        abi::TaskState::Cancelled
                    } else {
                        abi::TaskState::Done(abi::TaskResult {
                            exit_code: Some(code),
                            output: at_for_run,
                        })
                    }
                }
                Err(e) => abi::TaskState::Failed(e.to_string()),
            };
            guard.complete(state);
        });
        self.set_handle(id, runner.abort_handle());
        Ok(task)
    }

    /// Start a sub-agent.
    #[allow(clippy::too_many_arguments)]
    pub fn spawn_agent(
        self: &Arc<Self>,
        task: String,
        workdir: Option<String>,
        parent_depth: u32,
        parent_workdir: PathBuf,
        session_id: String,
        harness: String,
    ) -> Result<abi::Task, String> {
        if harness.is_empty() {
            return Err("an agent task needs a harness".to_string());
        }
        if !self.parts.components.contains_key(&harness) {
            let mut names: Vec<String> = self.parts.components.keys().cloned().collect();
            names.sort();
            return Err(format!(
                "unknown harness \"{harness}\"; this run offers: {}",
                names.join(", ")
            ));
        }
        let depth = parent_depth + 1;
        if depth > max_depth() {
            return Err(format!(
                "sub-agents cannot nest deeper than {} level(s)",
                max_depth()
            ));
        }
        if self.running(true) >= max_agents() {
            return Err(format!(
                "too many sub-agents (max {}); wait for or cancel one first",
                max_agents()
            ));
        }
        self.check_capacity(true)?;

        let id = self.table.next.fetch_add(1, Ordering::Relaxed);
        let dir = crate::sessions::session_dir(&format!("{session_id}/agents/agent-{id}"));
        let at = format!("agents/agent-{id}");
        let session = dir.to_string_lossy().to_string();
        // The record exists before the runner does. A cancel can reach this task before the
        // driver thread has created anything under `dir` — the job may still be sitting in
        // the queue behind another sub-agent — and a `meta.json` that was never written
        // cannot be corrected by a cancel that only rewrites an existing one. Writing it
        // here (synchronously, with the task the person gave the agent) means the record is
        // readable for exactly as long as the handle in the table is.
        let mut meta = crate::sessions::Meta::new(&session, &task);
        meta.harness = Some(harness.clone());
        meta.component_sha256 = Some(
            self.parts
                .harnesses
                .iter()
                .find(|h| h.name == harness)
                .map(|h| h.sha256.clone())
                .unwrap_or_default(),
        );
        if let Err(e) = meta.write(&dir) {
            eprintln!("orbitd: could not write the sub-agent's meta.json: {e}");
        }

        self.lock().insert(
            id,
            Entry {
                kind: abi::TaskKind::Agent,
                state: abi::TaskState::Running,
                at: at.clone(),
                session: Some(dir),
                handle: None,
                killed: Arc::new(AtomicBool::new(false)),
                inflight: self.parts.inflight.child_of(),
                depth,
                harness: harness.clone(),
            },
        );
        self.record_start(id, &abi::TaskKind::Agent, &at, &harness);

        let job = AgentJob {
            id,
            task,
            session,
            harness,
            workdir,
            parent_workdir,
            depth,
            inflight: self.lock().get(&id).map(|e| e.inflight.clone()).expect("just inserted"),
        };
        self.ensure_driver();
        if self.agent_tx.send(job).is_err() {
            self.finish(id, abi::TaskState::Failed("the agent driver is not running".to_string()));
            return Err("the agent driver is not running".to_string());
        }
        Ok(abi::Task {
            id,
            kind: abi::TaskKind::Agent,
            state: abi::TaskState::Running,
            at,
        })
    }

    /// Runs on the driver thread.
    async fn run_agent(self: Arc<Self>, job: AgentJob) {
        let resolved = match &job.workdir {
            Some(dir) => {
                let path = std::path::Path::new(dir);
                let joined = if path.is_absolute() {
                    path.to_path_buf()
                } else {
                    job.parent_workdir.join(path)
                };
                if let Err(e) = std::fs::create_dir_all(&joined) {
                    self.finish(
                        job.id,
                        abi::TaskState::Failed(format!("creating {}: {e}", joined.display())),
                    );
                    return;
                }
                Some(joined)
            }
            None => None,
        };
        let killed = self
            .lock()
            .get(&job.id)
            .map(|e| e.killed.clone())
            .unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
        // The sub-agent's own session directory, so a panic or an abort still leaves a record
        // there instead of a meta.json that says "running" forever.
        let session_dir = self.lock().get(&job.id).and_then(|e| e.session.clone());
        let parts = self.parts.clone();
        let tasks = self.clone();
        let id = job.id;
        let guard = FinishGuard::new(self.clone(), id, killed.clone(), session_dir);
        let killed_for_run = killed.clone();
        let runner = tokio::spawn(async move {
            let guard = guard;
            let outcome = run_subagent(
                parts,
                tasks,
                job.task,
                job.session,
                id,
                job.inflight,
                job.depth,
                resolved,
                job.harness,
            )
            .await;
            let state = if killed_for_run.load(Ordering::Relaxed) {
                abi::TaskState::Cancelled
            } else {
                match outcome {
                    Ok(summary) => abi::TaskState::Done(abi::TaskResult {
                        exit_code: None,
                        output: summary,
                    }),
                    Err(e) if e.starts_with("cancelled") => abi::TaskState::Cancelled,
                    Err(e) => abi::TaskState::Failed(e),
                }
            };
            guard.complete(state);
        });
        self.set_handle(id, runner.abort_handle());
        // An abort is not an error here: whoever aborted has already recorded the outcome,
        // and the guard covers the case where the runner died for another reason.
        let _ = runner.await;
    }

    /// Called by the driver once a runner task exists, so cancel can abort it.
    ///
    /// The handle is installed later than the entry, so a cancel that arrives in between finds
    /// nothing to abort. In that case the task is already terminal (or marked killed) and the
    /// runner must be stopped now, not left to finish a sub-agent's whole model loop.
    pub fn set_handle(&self, id: u32, handle: tokio::task::AbortHandle) {
        let stop_now = {
            let mut guard = self.lock();
            match guard.get_mut(&id) {
                Some(entry) if !is_terminal(&entry.state) && !entry.killed.load(Ordering::Relaxed) => {
                    entry.handle = Some(handle.clone());
                    false
                }
                _ => true,
            }
        };
        if stop_now {
            handle.abort();
        }
    }

    fn check_capacity(&self, agent: bool) -> Result<(), String> {
        let total = self.running(false);
        if total >= max_tasks() {
            return Err(format!(
                "too many running tasks (max {}); wait for or cancel one first",
                max_tasks()
            ));
        }
        if agent && self.running(true) >= max_agents() {
            return Err(format!(
                "too many sub-agents (max {}); wait for or cancel one first",
                max_agents()
            ));
        }
        Ok(())
    }

    /// Record a terminal state; the first terminal record wins.
    ///
    /// Returns whether this call installed the state. A caller that also has to update some
    /// record outside the table (a sub-agent's own `meta.json`) must only write when it won:
    /// a runner that finished a moment earlier has already recorded what really happened, and
    /// a late cancel overwriting that would make the two records disagree.
    fn finish(&self, id: u32, state: abi::TaskState) -> bool {
        let recorded = {
            let mut guard = self.lock();
            match guard.get_mut(&id) {
                Some(entry) if !is_terminal(&entry.state) => {
                    entry.state = state.clone();
                    Some((entry.kind.clone(), entry.at.clone()))
                }
                // Already terminal: the first record wins. Cancelling something that finished
                // a moment ago must not rewrite what it actually did.
                _ => None,
            }
        };
        let Some((kind, at)) = recorded else {
            return false;
        };
        self.record_end(id, &kind, &at, &state);
        self.notify.notify_waiters();
        self.trim();
        true
    }

    /// Whether a cancel already asked this task to stop. A runner checks this before it
    /// writes its own "running" record, so it cannot overwrite the cancellation that was
    /// written a moment earlier.
    pub fn was_killed(&self, id: u32) -> bool {
        self.lock()
            .get(&id)
            .map(|e| e.killed.load(Ordering::Relaxed))
            .unwrap_or(false)
    }

    pub fn state(&self, id: u32) -> Result<abi::TaskState, String> {
        let guard = self.lock();
        let Some(entry) = guard.get(&id) else {
            return Err(unknown(id));
        };
        Ok(entry.state.clone())
    }

    /// Wait until the task stops or the timeout expires; a timeout leaves it running.
    ///
    /// Waking on a notification instead of polling keeps a 10-minute wait from costing 30,000
    /// wakeups, and it answers as soon as the task ends rather than up to 20 ms later.
    pub async fn wait(&self, id: u32, timeout_s: u32) -> Result<abi::TaskState, String> {
        let deadline =
            tokio::time::Instant::now() + Duration::from_secs(u64::from(timeout_s.max(1)));
        loop {
            // Register interest before reading the state, so an end between the two is not
            // missed.
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let state = self.state(id)?;
            if is_terminal(&state) {
                return Ok(state);
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return Ok(state);
            }
            tokio::select! {
                _ = &mut notified => {}
                _ = tokio::time::sleep_until(deadline) => return self.state(id),
            }
        }
    }

    /// Stop a task: kill what it owns, then abort its runner.
    pub fn cancel(&self, id: u32) -> Result<abi::TaskState, String> {
        let (session, inflight) = {
            let guard = self.lock();
            let Some(entry) = guard.get(&id) else {
                return Err(unknown(id));
            };
            // Cancelling something that already finished must not rewrite its record.
            if is_terminal(&entry.state) {
                return Ok(entry.state.clone());
            }
            (entry.session.clone(), entry.inflight.clone())
        };
        // Kill the process groups first: an abort would skip the runner's own cleanup.
        inflight.kill_own();
        if let Some(entry) = self.lock().get_mut(&id) {
            entry.killed.store(true, Ordering::Relaxed);
        }
        if let Some(entry) = self.lock().get_mut(&id) {
            if let Some(handle) = entry.handle.take() {
                handle.abort();
            }
        }
        // An agent task's own session directory must not stay "running" forever. Mark the
        // task settled first, then write the child's record only if this cancel is what
        // settled it: a runner that finished a moment earlier already wrote the real outcome
        // (before the guard records the state), and a late cancel must not overwrite it.
        let settled = self.finish(id, abi::TaskState::Cancelled);
        if settled {
            if let Some(dir) = session {
                // Written synchronously, before this returns. The runner has been aborted,
                // and a job still queued is aborted by `set_handle` before its first step, so
                // a cancelled task's record exists and says "cancelled" when cancel returns.
                record_agent_meta(&dir, &abi::TaskState::Cancelled);
            }
        }
        // The state after cancelling, not a guess: the runner may have finished a moment
        // before the abort landed, and then its result is the true one.
        self.state(id)
    }

    pub fn all(&self) -> Vec<abi::Task> {
        let guard = self.lock();
        let mut ids: Vec<u32> = guard.keys().copied().collect();
        ids.sort_unstable();
        ids.into_iter()
            .filter_map(|id| {
                let entry = guard.get(&id)?;
                Some(abi::Task {
                    id,
                    kind: entry.kind.clone(),
                    state: entry.state.clone(),
                    at: entry.at.clone(),
                })
            })
            .collect()
    }

    /// Stop everything: a session never ends with a live task behind it.
    pub fn stop_all(&self) {
        let ids: Vec<u32> = self.lock().keys().copied().collect();
        for id in ids {
            let _ = self.cancel(id);
        }
    }

    fn trim(&self) {
        let mut guard = self.lock();
        let mut finished: Vec<u32> = guard
            .iter()
            .filter(|(_, e)| is_terminal(&e.state))
            .map(|(id, _)| *id)
            .collect();
        if finished.len() <= KEEP {
            return;
        }
        finished.sort_unstable();
        let excess = finished.len() - KEEP;
        for id in finished.into_iter().take(excess) {
            guard.remove(&id);
        }
    }
}

fn is_terminal(state: &abi::TaskState) -> bool {
    !matches!(state, abi::TaskState::Running)
}

fn kind_str(kind: &abi::TaskKind) -> &'static str {
    match kind {
        abi::TaskKind::Shell => "shell",
        abi::TaskKind::Agent => "agent",
    }
}

fn kind_from_str(text: &str) -> abi::TaskKind {
    if text == "agent" {
        abi::TaskKind::Agent
    } else {
        abi::TaskKind::Shell
    }
}

/// One task state as a flat JSON object, for the ledger and back again.
fn state_json(state: &abi::TaskState) -> serde_json::Value {
    match state {
        abi::TaskState::Running => serde_json::json!({ "state": "running" }),
        abi::TaskState::Cancelled => serde_json::json!({ "state": "cancelled" }),
        abi::TaskState::Done(result) => serde_json::json!({
            "state": "done",
            "exit": result.exit_code,
            "output": result.output,
        }),
        abi::TaskState::Failed(error) => serde_json::json!({
            "state": "failed",
            "error": error,
        }),
    }
}

fn state_from_json(value: &serde_json::Value) -> abi::TaskState {
    match value["state"].as_str() {
        Some("done") => abi::TaskState::Done(abi::TaskResult {
            exit_code: value["exit"].as_u64().map(|v| v as u32),
            output: value["output"].as_str().unwrap_or("").to_string(),
        }),
        Some("cancelled") => abi::TaskState::Cancelled,
        Some("failed") => abi::TaskState::Failed(
            value["error"].as_str().unwrap_or("the task failed").to_string(),
        ),
        _ => abi::TaskState::Running,
    }
}

/// Sub-agent session directories whose record was already settled by a terminal write.
///
/// The terminal write (cancel, finish guard, resume replay) and the runner's per-turn
/// "running" progress write come from different threads. They are serialised on this set,
/// which is what makes the terminal state the last word: a progress write that was already
/// in flight either lands first (and is then overwritten by the terminal write) or sees the
/// mark and stays out. Without it, an abort that lands between a progress write's check and
/// its `write_atomic` can leave "running" behind after the only thing running is gone.
static SETTLED: LazyLock<Mutex<HashSet<PathBuf>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

fn settled() -> std::sync::MutexGuard<'static, HashSet<PathBuf>> {
    SETTLED.lock().unwrap_or_else(|e| e.into_inner())
}

/// Write a session's `meta.json` from the runner side, unless the session was settled.
///
/// Used by `agent_host::persist_meta`, which is also how a parent session records its own
/// progress; a parent's directory is never settled, so it is an ordinary write there.
pub(crate) fn write_agent_meta(dir: &Path, meta: &crate::sessions::Meta) {
    let settled = settled();
    if settled.contains(dir) {
        return;
    }
    if let Err(e) = meta.write(dir) {
        eprintln!("orbitd: could not write meta.json: {e}");
    }
}

/// Load the record that sits in `dir`.
///
/// `sessions::Meta::load` takes a *session id* and joins it onto the sessions root, which only
/// names the same directory when the argument is absolute. With a relative `ORBIT_HOME` (the
/// default `./.orbit`) a record's path is relative, so loading it by id would miss the file
/// that is right there and the caller would create a blank record over a real one.
pub(crate) fn meta_at(dir: &Path) -> Option<crate::sessions::Meta> {
    let absolute = if dir.is_absolute() {
        dir.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(dir)
    };
    crate::sessions::Meta::load(&absolute.to_string_lossy())
}

/// Write a sub-agent session's `meta.json` from its task state.
///
/// A sub-agent that is cancelled or dies must not leave its own record saying "running": that
/// is the file a person reads when they ask what this agent was doing.
///
/// Rewriting is not enough on its own. The quit path can run before the driver thread has
/// created the sub-agent's directory at all (a cancel of a task still queued behind another
/// agent), and a resume can replay a ledger entry whose directory an operator removed. In
/// both cases there is no file to rewrite, so the record has to be created here: "there is
/// no meta.json for a task that exists" is exactly the state this function exists to prevent.
fn record_agent_meta(dir: &Path, state: &abi::TaskState) {
    let status = match state {
        abi::TaskState::Cancelled => "cancelled",
        abi::TaskState::Failed(_) => "failed",
        abi::TaskState::Done(_) => "done",
        abi::TaskState::Running => return,
    };
    // Hold the settlement lock across the read, the create and the write: that is what makes
    // this the last write a running sub-agent's progress cannot undo.
    let mut settled = settled();
    let id = dir.to_string_lossy();
    let mut meta = match meta_at(dir) {
        Some(meta) => meta,
        // Nothing on disk yet: start from a blank record and write the outcome onto it.
        // `Meta::write` creates the directory, so this also works before the session exists.
        None => crate::sessions::Meta::new(&id, ""),
    };
    if meta.status == status {
        return;
    }
    meta.status = status.to_string();
    meta.finished = Some(crate::sessions::now_iso());
    settled.insert(dir.to_path_buf());
    let _ = meta.write(dir);
}

/// The one exit every runner takes.
///
/// Returned normally, it records the state it computed. Dropped early — a panic, or the abort
/// a cancel performs — it records what that means instead, so the table can never keep saying
/// `running` after the only thing that was running is gone.
struct FinishGuard {
    tasks: Arc<Tasks>,
    id: u32,
    killed: Arc<AtomicBool>,
    session: Option<PathBuf>,
    done: bool,
}

impl FinishGuard {
    fn new(tasks: Arc<Tasks>, id: u32, killed: Arc<AtomicBool>, session: Option<PathBuf>) -> Self {
        Self {
            tasks,
            id,
            killed,
            session,
            done: false,
        }
    }

    fn complete(mut self, state: abi::TaskState) {
        self.done = true;
        self.tasks.finish(self.id, state);
    }
}

impl Drop for FinishGuard {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        let state = if self.killed.load(Ordering::Relaxed) {
            abi::TaskState::Cancelled
        } else {
            abi::TaskState::Failed("the task runner stopped before it recorded a result".to_string())
        };
        if let Some(dir) = &self.session {
            record_agent_meta(dir, &state);
        }
        self.tasks.finish(self.id, state);
    }
}

fn unknown(id: u32) -> String {
    format!(
        "unknown task {id} (no record of it in this session: it was never started here, or \
         its record was trimmed)"
    )
}
