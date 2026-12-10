//! Sub-agents: the model spawns another instance of itself, and the host runs it.
//!
//! The shape is `jobs`' shape — spawn a handle, then poll/wait/cancel — for the same reason:
//! how much parallelism to use is the model's decision, and the harness only supplies the
//! mechanism.
//!
//! **Why a driver thread exists.** wasmtime refuses to recurse into `run_concurrent`
//! ("Recursive `StoreContextMut::run_concurrent` calls not supported"); the guard is
//! thread-local, so it fires even for a different store. Whoever is inside a parent's event
//! loop therefore cannot drive a child. So every running sub-agent is driven from one
//! dedicated thread, and one thread is enough for all of them: the guard is set and reset
//! around each poll, so a single-threaded executor multiplexes many children's futures
//! (measured: four nested agents on one driver thread in 3.2 ms).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use wasmtime::component::{Component, Linker};
use wasmtime::Engine;

use crate::agent_host::{run_subagent, HostState, Inflight};

use crate::agent_host::bindings::freeorbit::agent::subagents as abi;

/// How many sub-agents may run at once under one session.
fn max_agents() -> usize {
    std::env::var("ORBIT_MAX_SUBAGENTS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(4)
}

/// How deep the nesting may go before `spawn` refuses. 1 means "a child may not spawn".
fn max_depth() -> u32 {
    std::env::var("ORBIT_MAX_SUBAGENT_DEPTH")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(2)
}

/// A sub-agent's record. The driver writes `state`; the parent's host calls read it.
pub struct Entry {
    pub task: String,
    pub session: String,
    /// How deep this sub-agent sits, so its own spawns know their limit.
    pub depth: u32,
    /// Where its commands run; None means the parent's directory.
    pub workdir: Option<String>,
    pub state: Arc<Mutex<abi::AgentState>>,
    /// Every process group this sub-agent owns, so cancelling it stops them.
    pub inflight: Inflight,
    pub done: Arc<tokio::sync::Notify>,
    pub handle: Option<tokio::task::JoinHandle<()>>,
}

struct Table {
    next: AtomicU32,
    entries: Mutex<HashMap<u32, Entry>>,
}

/// What a driver needs to instantiate a sub-agent.
#[derive(Clone)]
pub struct Parts {
    pub engine: Engine,
    pub component: Component,
    pub linker: Linker<HostState>,
    /// One registry for the whole tree: a sub-agent's command must not look like a stray to
    /// its parent's reaper, which would kill it mid-run.
    pub inflight: Inflight,
}

/// One driver thread owns every running sub-agent of one session tree.
pub struct Driver {
    start: tokio::sync::mpsc::UnboundedSender<u32>,
    table: Arc<Table>,
    parts: Arc<Parts>,

}

impl Driver {
    pub fn new(parts: Arc<Parts>) -> Arc<Self> {
        let Parts {
            engine,
            component,
            linker,
            inflight: _,
        } = (*parts).clone();
        let (start, mut rx) = tokio::sync::mpsc::unbounded_channel::<u32>();
        let table = Arc::new(Table {
            next: AtomicU32::new(1),
            entries: Mutex::new(HashMap::new()),
        });
        let driver = Arc::new(Self {
            start,
            table: table.clone(),
            parts: parts.clone(),
        });

        let driver_for_thread = driver.clone();
        std::thread::Builder::new()
            .name("orbit-subagents".to_string())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(e) => {
                        eprintln!("orbitd: cannot start the sub-agent driver: {e}");
                        return;
                    }
                };
                rt.block_on(async move {
                    while let Some(id) = rx.recv().await {
                        let Some(view) = driver_for_thread.entry(id) else {
                            continue;
                        };
                        let entry_depth = view.depth;
                        let state = view.state.clone();
                        let inflight = view.inflight.clone();
                        let done = view.done.clone();
                        let task = view.task.clone();
                        let session = view.session.clone();
                        let workdir = view.workdir.clone();
                        let driver = driver_for_thread.clone();
                        let engine = engine.clone();
                        let component = component.clone();
                        let linker = linker.clone();
                        let handle = tokio::spawn(async move {
                            let outcome = run_subagent(
                                driver.clone(),
                                &engine,
                                &component,
                                &linker,
                                task,
                                session,
                                id,
                                inflight,
                                entry_depth,
                                workdir,
                            )
                            .await;
                            let next = match outcome {
                                Ok(summary) => abi::AgentState::Finished(summary),
                                Err(e) => {
                                    if e.starts_with("cancelled") {
                                        abi::AgentState::Cancelled
                                    } else {
                                        abi::AgentState::Failed(e)
                                    }
                                }
                            };
                            if let Ok(mut guard) = state.lock() {
                                // A cancel that landed first wins: do not overwrite it.
                                if matches!(*guard, abi::AgentState::Running) {
                                    *guard = next;
                                }
                            }
                            done.notify_waiters();
                        });
                        driver_for_thread.set_handle(id, handle);
                    }
                });
            })
            .ok();

        driver
    }

    fn entry(&self, id: u32) -> Option<EntryView> {
        let guard = self.table.entries.lock().ok()?;
        let entry = guard.get(&id)?;
        Some(EntryView {
            task: entry.task.clone(),
            session: entry.session.clone(),
            depth: entry.depth,
            workdir: entry.workdir.clone(),
            state: entry.state.clone(),
            inflight: entry.inflight.clone(),
            done: entry.done.clone(),
        })
    }

    fn set_handle(&self, id: u32, handle: tokio::task::JoinHandle<()>) {
        if let Ok(mut guard) = self.table.entries.lock() {
            if let Some(entry) = guard.get_mut(&id) {
                entry.handle = Some(handle);
            }
        }
    }

    /// Start a sub-agent. Returns immediately with its handle record.
    pub fn spawn(
        &self,
        task: String,
        session: String,
        parent_depth: u32,
        workdir: Option<String>,
    ) -> Result<abi::Agent, String> {
        let max_depth = max_depth();
        if parent_depth + 1 > max_depth {
            return Err(format!(
                "sub-agents cannot nest deeper than {max_depth} level(s)"
            ));
        }
        let running = self
            .table
            .entries
            .lock()
            .map(|g| {
                g.values()
                    .filter(|e| {
                        e.state
                            .lock()
                            .map(|s| matches!(*s, abi::AgentState::Running))
                            .unwrap_or(false)
                    })
                    .count()
            })
            .unwrap_or(0);
        if running >= max_agents() {
            return Err(format!(
                "too many sub-agents (max {}); wait for or cancel one first",
                max_agents()
            ));
        }

        let id = self.table.next.fetch_add(1, Ordering::Relaxed);
        let state = Arc::new(Mutex::new(abi::AgentState::Running));
        let done = Arc::new(tokio::sync::Notify::new());
        let entry = Entry {
            task: task.clone(),
            session: session.clone(),
            depth: parent_depth + 1,
            workdir,
            state: state.clone(),
            // The child's own registry (plus the tree's, for stray detection): cancelling
            // this child must not touch a sibling's command.
            inflight: self.parts.inflight.child_of(),
            done,
            handle: None,
        };
        if let Ok(mut guard) = self.table.entries.lock() {
            // Keep the table bounded: forget finished agents beyond a few.
            let mut finished: Vec<u32> = guard
                .iter()
                .filter(|(_, e)| {
                    e.state
                        .lock()
                        .map(|s| !matches!(*s, abi::AgentState::Running))
                        .unwrap_or(false)
                })
                .map(|(id, _)| *id)
                .collect();
            finished.sort_unstable();
            let excess = finished.len().saturating_sub(16);
            for old in finished.into_iter().take(excess) {
                guard.remove(&old);
            }
            guard.insert(id, entry);
        }
        if self.start.send(id).is_err() {
            return Err("the sub-agent driver is not running".to_string());
        }
        Ok(abi::Agent {
            id,
            state: abi::AgentState::Running,
            session,
        })
    }

    pub fn parts(&self) -> Arc<Parts> {
        self.parts.clone()
    }

    /// The id the next spawn will receive, for naming its session directory.
    pub fn peek_next_id(&self) -> u32 {
        self.table.next.load(Ordering::Relaxed)
    }

    pub fn state(&self, id: u32) -> Result<abi::AgentState, String> {
        let Some(view) = self.entry(id) else {
            return Err(unknown(id));
        };
        view.state
            .lock()
            .map(|s| s.clone())
            .map_err(|_| "the sub-agent record is poisoned".to_string())
    }

    /// Wait until it stops or the timeout expires; a timeout leaves it running.
    pub async fn wait(&self, id: u32, timeout_s: u32) -> Result<abi::AgentState, String> {
        let Some(view) = self.entry(id) else {
            return Err(unknown(id));
        };
        let deadline = tokio::time::Instant::now()
            + Duration::from_secs(u64::from(timeout_s.max(1)));
        loop {
            {
                let state = view
                    .state
                    .lock()
                    .map(|s| s.clone())
                    .map_err(|_| "the sub-agent record is poisoned".to_string())?;
                if !matches!(state, abi::AgentState::Running) {
                    return Ok(state);
                }
            }
            if tokio::time::Instant::now() >= deadline {
                return Ok(abi::AgentState::Running);
            }
            let _ = tokio::time::timeout(Duration::from_millis(200), view.done.notified()).await;
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Stop a sub-agent: abort its run and kill every process group it owns.
    pub fn cancel(&self, id: u32) -> Result<abi::AgentState, String> {
        // Cancelling something that already finished must not rewrite its record.
        {
            let guard = self
                .table
                .entries
                .lock()
                .map_err(|_| "the sub-agent table is poisoned".to_string())?;
            let Some(entry) = guard.get(&id) else {
                return Err(unknown(id));
            };
            let current = entry
                .state
                .lock()
                .map(|s| s.clone())
                .map_err(|_| "the sub-agent record is poisoned".to_string())?;
            if !matches!(current, abi::AgentState::Running) {
                return Ok(current);
            }
        }
        // Aborting the run skips its own cleanup, so the record has to be finished here —
        // but only after the task has actually stopped: its first act is to write
        // "running", and that write can land after ours if we race it.
        let session_of = |driver: &Self, id: u32| -> Option<String> {
            driver
                .table
                .entries
                .lock()
                .ok()
                .and_then(|g| g.get(&id).map(|e| e.session.clone()))
        };
        let abort_and_settle = |driver: &Self, id: u32| {
            let _ = driver.table.entries.lock().map(|g| {
                if let Some(entry) = g.get(&id) {
                    if let Some(handle) = entry.handle.as_ref() {
                        handle.abort();
                    }
                }
            });
            for _ in 0..40 {
                let finished = driver
                    .table
                    .entries
                    .lock()
                    .ok()
                    .and_then(|g| g.get(&id).and_then(|e| e.handle.as_ref().map(|h| h.is_finished())))
                    .unwrap_or(true);
                if finished {
                    return;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        let session_written = session_of(self, id);
        abort_and_settle(self, id);
        if let Some(session) = session_written {
            let mut meta = crate::sessions::Meta::load(&session)
                .unwrap_or_else(|| crate::sessions::Meta::new(&session, "sub-agent"));
            meta.status = "cancelled".to_string();
            meta.summary = None;
            meta.finished = Some(crate::sessions::now_iso());
            let _ = meta.write(std::path::Path::new(&session));
        }
        let handle = {
            let guard = self
                .table
                .entries
                .lock()
                .map_err(|_| "the sub-agent table is poisoned".to_string())?;
            let Some(entry) = guard.get(&id) else {
                return Err(unknown(id));
            };
            // Its commands must stop before its future is dropped, or the group kill has
            // nothing left to address.
            entry.inflight.kill_own();
            entry.handle.as_ref().map(|h| h.abort());
            if let Ok(mut state) = entry.state.lock() {
                *state = abi::AgentState::Cancelled;
            }
            entry.done.notify_waiters();
            entry.handle.is_some()
        };
        let _ = handle;
        Ok(abi::AgentState::Cancelled)
    }

    pub fn all(&self) -> Vec<abi::Agent> {
        let Ok(guard) = self.table.entries.lock() else {
            return Vec::new();
        };
        let mut ids: Vec<u32> = guard.keys().copied().collect();
        ids.sort_unstable();
        ids.into_iter()
            .filter_map(|id| {
                let entry = guard.get(&id)?;
                Some(abi::Agent {
                    id,
                    state: entry.state.lock().map(|s| s.clone()).ok()?,
                    session: entry.session.clone(),
                })
            })
            .collect()
    }

    /// Stop everything: a session never ends with a live sub-agent behind it.
    pub fn stop_all(&self) {
        let ids: Vec<u32> = self
            .table
            .entries
            .lock()
            .map(|g| g.keys().copied().collect())
            .unwrap_or_default();
        for id in ids {
            let _ = self.cancel(id);
        }
    }
}

struct EntryView {
    task: String,
    session: String,
    depth: u32,
    workdir: Option<String>,
    state: Arc<Mutex<abi::AgentState>>,
    inflight: Inflight,
    done: Arc<tokio::sync::Notify>,
}

fn unknown(id: u32) -> String {
    format!("unknown sub-agent {id} (sub-agents do not survive a process restart)")
}
