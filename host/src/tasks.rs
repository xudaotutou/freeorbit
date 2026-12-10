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

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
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

/// Where agent tasks are instantiated from.
pub struct Parts {
    pub engine: Engine,
    pub component: Component,
    pub linker: Linker<HostState>,
    /// One in-flight registry for the whole tree: a sub-agent's command must not look like a
    /// stray to its parent's reaper, which would kill it mid-run.
    pub inflight: Inflight,
    /// A sub-agent may start its own sub-agents only if the run allowed them; depth caps
    /// bound it further.
    pub allow_subagents: bool,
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
}

struct Table {
    next: AtomicU32,
    entries: Mutex<HashMap<u32, Entry>>,
}

struct AgentJob {
    id: u32,
    task: String,
    session: String,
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
}

impl Tasks {
    pub fn new(parts: Arc<Parts>) -> Arc<Self> {
        let (agent_tx, mut agent_rx) = tokio::sync::mpsc::unbounded_channel::<AgentJob>();
        let table = Arc::new(Table {
            next: AtomicU32::new(1),
            entries: Mutex::new(HashMap::new()),
        });
        Arc::new(Self {
            table,
            parts,
            agent_tx,
            agent_rx: Mutex::new(Some(agent_rx)),
        })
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
        let runner = tokio::spawn(async move {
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
            tasks.finish(id, state);
        });
        let handle = runner.abort_handle();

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
                at,
                session: None,
                handle: Some(handle),
                killed,
                inflight,
                depth: 0,
            },
        );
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
    ) -> Result<abi::Task, String> {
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
            },
        );

        let job = AgentJob {
            id,
            task,
            session,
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
        let parts = self.parts.clone();
        let tasks = self.clone();
        let id = job.id;
        let runner = tokio::spawn(async move {
            run_subagent(
                parts,
                tasks,
                job.task,
                job.session,
                id,
                job.inflight,
                job.depth,
                resolved,
            )
            .await
        });
        self.set_handle(id, runner.abort_handle());
        let outcome = match runner.await {
            Ok(result) => result,
            Err(_) => return, // aborted: cancel has already written the record
        };
        if killed.load(Ordering::Relaxed) {
            self.finish(job.id, abi::TaskState::Cancelled);
            return;
        }
        let state = match outcome {
            Ok(summary) => abi::TaskState::Done(abi::TaskResult {
                exit_code: None,
                output: summary,
            }),
            Err(e) if e.starts_with("cancelled") => abi::TaskState::Cancelled,
            Err(e) => abi::TaskState::Failed(e),
        };
        self.finish(job.id, state);
    }

    /// Called by the driver once a runner task exists, so cancel can abort it.
    pub fn set_handle(&self, id: u32, handle: tokio::task::AbortHandle) {
        if let Some(entry) = self.lock().get_mut(&id) {
            entry.handle = Some(handle);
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

    fn finish(&self, id: u32, state: abi::TaskState) {
        {
            let mut guard = self.lock();
            let Some(entry) = guard.get_mut(&id) else {
                return;
            };
            if is_terminal(&entry.state) {
                return;
            }
            entry.state = state;
        }
        self.trim();
    }

    pub fn state(&self, id: u32) -> Result<abi::TaskState, String> {
        let guard = self.lock();
        let Some(entry) = guard.get(&id) else {
            return Err(unknown(id));
        };
        Ok(entry.state.clone())
    }

    /// Wait until the task stops or the timeout expires; a timeout leaves it running.
    pub async fn wait(&self, id: u32, timeout_s: u32) -> Result<abi::TaskState, String> {
        let deadline =
            tokio::time::Instant::now() + Duration::from_secs(u64::from(timeout_s.max(1)));
        loop {
            let state = self.state(id)?;
            if is_terminal(&state) {
                return Ok(state);
            }
            if tokio::time::Instant::now() >= deadline {
                return Ok(state);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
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
        // An agent task's own session directory must not stay "running" forever. Its first
        // act is to write "running", which can land after ours, so write twice with a short
        // gap rather than racing it once.
        if let Some(dir) = session {
            for attempt in 0..2 {
                if attempt > 0 {
                    std::thread::sleep(Duration::from_millis(20));
                }
                if let Some(mut meta) = crate::sessions::Meta::load(&dir.to_string_lossy()) {
                    if meta.status == "cancelled" {
                        continue;
                    }
                    meta.status = "cancelled".to_string();
                    meta.finished = Some(crate::sessions::now_iso());
                    let _ = meta.write(&dir);
                }
            }
        }
        self.finish(id, abi::TaskState::Cancelled);
        Ok(abi::TaskState::Cancelled)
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
        if finished.len() <= 16 {
            return;
        }
        finished.sort_unstable();
        let excess = finished.len() - 16;
        for id in finished.into_iter().take(excess) {
            guard.remove(&id);
        }
    }
}

fn is_terminal(state: &abi::TaskState) -> bool {
    !matches!(state, abi::TaskState::Running)
}

fn unknown(id: u32) -> String {
    format!("unknown task {id} (background tasks do not survive a process restart)")
}
