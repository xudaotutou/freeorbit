//! A session directory: open it, list its siblings, read what it holds, and write the two
//! things a person is allowed to write (an inbox line and a stop request).

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context, Result};

use crate::meta::Meta;
use crate::timeline::{self, Event};
use crate::HUMAN_DIR;

/// One open session directory.
///
/// Cheap to construct: opening does not read anything, so a caller can open on every tick.
#[derive(Debug, Clone)]
pub struct Session {
    dir: PathBuf,
}

impl Session {
    /// Open the session at `dir`.
    ///
    /// Fails only when `dir` is not a directory. Everything inside it is optional — a brand
    /// new session has no transcript yet, and a torn file reads as an absence.
    pub fn open(dir: &Path) -> Result<Self> {
        if !dir.is_dir() {
            return Err(anyhow!("no session directory at {}", dir.display()));
        }
        Ok(Self {
            dir: dir.to_path_buf(),
        })
    }

    /// The session's directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The session id from `meta.json`, falling back to the directory name.
    pub fn id(&self) -> String {
        let meta = self.meta();
        if !meta.session.is_empty() {
            return meta.session;
        }
        self.dir
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_default()
    }

    /// The metadata, with defaults for anything missing.
    pub fn meta(&self) -> Meta {
        Meta::load(&self.dir)
    }

    /// `transcript.json`: the model's working memory, not evidence.
    pub fn transcript_path(&self) -> PathBuf {
        self.dir.join("transcript.json")
    }

    /// `log/tasks/index.jsonl`: the append-only record of background tasks.
    pub fn ledger_path(&self) -> PathBuf {
        self.dir.join("log").join("tasks").join("index.jsonl")
    }

    /// `exec.jsonl`: what the host actually ran, chained. Written by the host, not the model.
    pub fn exec_log_path(&self) -> PathBuf {
        self.dir.join("exec.jsonl")
    }

    /// `human/inbox.jsonl` (or wherever `ORBIT_HUMAN_DIR` moved it).
    pub fn human_inbox_path(&self) -> PathBuf {
        human_inbox_path(&self.dir)
    }

    /// `stop`: touch it to ask the host to stop the command that is running now.
    pub fn stop_path(&self) -> PathBuf {
        self.dir.join("stop")
    }

    /// Whether the host currently holds the session's lock.
    pub fn is_running(&self) -> bool {
        is_running(&self.dir)
    }

    /// The background tasks this session started, as the ledger records them.
    ///
    /// `log/tasks/index.jsonl` is append-only: a `start` line and, if the task ended, an
    /// `end` line with the state. This merges the two by id so a caller sees one row per
    /// task, and keeps `harness` from the start line: that is the field that says *which
    /// loop approached a subtask*, which is otherwise invisible outside the transcript.
    pub fn tasks(&self) -> Vec<Task> {
        let text = match std::fs::read_to_string(self.ledger_path()) {
            Ok(text) => text,
            Err(_) => return Vec::new(),
        };
        let mut tasks: Vec<Task> = Vec::new();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
                continue;
            };
            let Some(id) = value["id"].as_u64() else {
                continue;
            };
            let id = id as u32;
            let event = value["event"].as_str().unwrap_or("");
            match event {
                "start" => tasks.push(Task {
                    id,
                    kind: value["kind"].as_str().unwrap_or("").to_string(),
                    harness: value["harness"].as_str().map(str::to_string),
                    at: value["at"].as_str().unwrap_or("").to_string(),
                    state: "running".to_string(),
                    output: None,
                }),
                "end" => {
                    let state = value["state"].as_str().unwrap_or("done").to_string();
                    let output = value["output"].as_str().map(str::to_string);
                    match tasks.iter_mut().find(|task| task.id == id) {
                        Some(task) => {
                            task.state = state;
                            task.output = output;
                        }
                        None => tasks.push(Task {
                            id,
                            kind: value["kind"].as_str().unwrap_or("").to_string(),
                            harness: value["harness"].as_str().map(str::to_string),
                            at: value["at"].as_str().unwrap_or("").to_string(),
                            state,
                            output,
                        }),
                    }
                }
                _ => {}
            }
        }
        tasks
    }

    /// The session's timeline, optionally skipping everything up to `since`.
    ///
    /// `since` is the last `seq` the caller has already seen: the returned events all have
    /// a greater `seq`. Their `seq` values are absolute, so paging composes.
    pub fn timeline(&self, since: Option<usize>) -> Vec<Event> {
        timeline::build(self, since)
    }

    /// A cheap fingerprint of the files the timeline is built from: `(len, mtime_ms)` for
    /// the transcript, the task ledger, and the exec record. Used to skip re-parsing an unchanged
    /// session; missing files fingerprint as zeroes.
    pub fn source_stamp(&self) -> (u64, u64, u64, u64, u64, u64) {
        let (transcript_len, transcript_mtime) = stamp(&self.transcript_path());
        let (ledger_len, ledger_mtime) = stamp(&self.ledger_path());
        let (exec_len, exec_mtime) = stamp(&self.exec_log_path());
        (
            transcript_len,
            transcript_mtime,
            ledger_len,
            ledger_mtime,
            exec_len,
            exec_mtime,
        )
    }

    /// Send one line to the human's inbox: `<session>/human/inbox.jsonl`, or the directory
    /// `ORBIT_HUMAN_DIR` names (absolute, or relative to the session) — the same resolution
    /// the host uses when reading.
    ///
    /// Append-only by construction; the directories are created if they do not exist yet.
    /// The transcript is never touched.
    pub fn send_human(&self, line: &str) -> Result<()> {
        let line = line.trim_end_matches(['\n', '\r']);
        if line.trim().is_empty() {
            return Err(anyhow!("refusing to send an empty message to the human inbox"));
        }
        let path = self.human_inbox_path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("could not create {}", parent.display()))?;
        }
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .with_context(|| format!("could not open {}", path.display()))?;
        writeln!(file, "{line}")
            .with_context(|| format!("could not append to {}", path.display()))?;
        Ok(())
    }

    /// Touch the stop file. The host removes it when it acts on it, so this only creates it.
    pub fn request_stop(&self) -> Result<()> {
        let path = self.stop_path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("could not create {}", parent.display()))?;
        }
        std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .open(&path)
            .with_context(|| format!("could not touch {}", path.display()))?;
        Ok(())
    }

    /// List the sessions under `home/sessions`, newest first (by `started`, then id).
    ///
    /// Directories without a readable `meta.json`, and directories whose metadata has no
    /// session id, are not sessions and are skipped. An unreadable root is an empty list,
    /// not an error: on a fresh install there is nothing there yet.
    pub fn list(home: &Path) -> Vec<SessionInfo> {
        let mut out = Vec::new();
        let Ok(entries) = std::fs::read_dir(home.join("sessions")) else {
            return out;
        };
        for entry in entries.flatten() {
            let dir = entry.path();
            if !dir.is_dir() {
                continue;
            }
            let meta = Meta::load(&dir);
            if meta.session.is_empty() {
                continue;
            }
            out.push(SessionInfo {
                running: is_running(&dir),
                dir,
                meta,
            });
        }
        out.sort_by(|a, b| {
            b.meta
                .started
                .cmp(&a.meta.started)
                .then_with(|| a.meta.session.cmp(&b.meta.session))
        });
        out
    }
}

/// One background task of a session, as `log/tasks/index.jsonl` records it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Task {
    pub id: u32,
    /// `shell` or `agent`.
    pub kind: String,
    /// Which harness ran it, for an `agent` task; `None` for a shell task and for records
    /// written before harnesses were chosen at delegation time.
    pub harness: Option<String>,
    /// Log path (shell) or session directory (agent), relative to the session.
    pub at: String,
    /// `running`, `done`, `failed`, `cancelled`.
    pub state: String,
    /// The agent's summary or the shell task's log path, when it ended.
    pub output: Option<String>,
}

/// One session as [`Session::list`] reports it.
#[derive(Debug, Clone)]
pub struct SessionInfo {
    /// The session's directory.
    pub dir: PathBuf,
    /// Its metadata, with defaults for missing fields.
    pub meta: Meta,
    /// Whether the host currently holds the session's lock.
    pub running: bool,
}

impl SessionInfo {
    /// The session id (`meta.json`'s `session` field; listing skips sessions without one).
    pub fn id(&self) -> &str {
        &self.meta.session
    }

    /// Open this session.
    pub fn session(&self) -> Result<Session> {
        Session::open(&self.dir)
    }
}

/// Resolve the human inbox the way the host does (`session_inbox` in `host/src/agent_host.rs`):
///
/// - `ORBIT_HUMAN_DIR`, when set, replaces the location outright — absolute as-is, a
///   relative path joined onto the session directory.
/// - Otherwise it is `<session>/human/inbox.jsonl`.
///
/// The legacy `<session>/inbox.jsonl` is deliberately not written: the host switches to the
/// new location the moment this file exists, and P0-2 made the new location the one owner.
pub fn human_inbox_path(session_dir: &Path) -> PathBuf {
    if let Some(dir) = std::env::var_os("ORBIT_HUMAN_DIR") {
        let dir = PathBuf::from(dir);
        let dir = if dir.is_absolute() {
            dir
        } else {
            session_dir.join(dir)
        };
        return dir.join("inbox.jsonl");
    }
    session_dir.join(HUMAN_DIR).join("inbox.jsonl")
}

/// Where a person's words go for a session identified by id, from the *outside*.
///
/// Two doors write here — the console API and `orbitd say` — and they used to disagree,
/// which is worse than either choice: the console wrote `<home>/human/<id>/` (the directory a
/// launched agent mounts read-only at `/human`) while everything else wrote
/// `<session>/human/`. A message sent from the terminal to a console-launched session landed
/// in a file the host never reads, and the terminal said it was delivered.
///
/// The rule, in order:
///
/// 1. `ORBIT_HUMAN_DIR`, when the deployment moved it (absolute, or relative to the session).
/// 2. `<home>/human/<id>/`, when it exists — the shape both launchers create.
/// 3. `<session>/human/` — the default for a session started by hand.
pub fn human_inbox_for(home: &Path, session: &str) -> PathBuf {
    let session_dir = home.join("sessions").join(session);
    if std::env::var_os("ORBIT_HUMAN_DIR").is_some() {
        return human_inbox_path(&session_dir);
    }
    let launched = home.join("human").join(session);
    if launched.is_dir() {
        return launched.join("inbox.jsonl");
    }
    session_dir.join(HUMAN_DIR).join("inbox.jsonl")
}

/// Append one line to a session's human channel, creating the directory if needed.
///
/// One message is one line: the inbox is line-oriented and the host drains it at a turn
/// boundary. Append, never truncate — a restart must not lose a conversation.
pub fn send_human(home: &Path, session: &str, text: &str) -> std::io::Result<()> {
    let path = human_inbox_for(home, session);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?;
    writeln!(file, "{text}")
}

/// A lock file is held for the length of a run, so asking the kernel about it is what
/// "live" means. The file itself survives the run; the lock does not.
#[cfg(unix)]
pub fn is_running(dir: &Path) -> bool {
    use std::os::unix::io::AsRawFd;

    extern "C" {
        #[link_name = "flock"]
        fn flock(fd: i32, operation: i32) -> i32;
    }

    const LOCK_EX: i32 = 2;
    const LOCK_NB: i32 = 4;

    let lock = dir.join(".lock");
    if !lock.exists() {
        return false;
    }
    // LOCK_NB: success means nobody holds it (so the session is idle); failure means the
    // host is live. Dropping the file releases whatever we took.
    match std::fs::File::open(&lock) {
        Ok(file) => {
            let rc = unsafe { flock(file.as_raw_fd(), LOCK_EX | LOCK_NB) };
            rc != 0
        }
        Err(_) => false,
    }
}

/// Without `flock` there is no dependable answer, so claim nothing.
#[cfg(not(unix))]
pub fn is_running(_dir: &Path) -> bool {
    false
}

fn stamp(path: &Path) -> (u64, u64) {
    let Ok(meta) = std::fs::metadata(path) else {
        return (0, 0);
    };
    let mtime = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0);
    (meta.len(), mtime)
}
