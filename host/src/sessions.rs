//! Session layout, metadata and the per-session lock.
//!
//! A session is a plain directory under `$ORBIT_HOME/sessions/<id>` — the same layout the
//! shell driver used, so nothing on disk changed meaning when the CLI moved to Rust.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context, Result};

pub const DEFAULT_HOME: &str = ".orbit";

/// Root that holds every session (`$ORBIT_HOME`, default `./.orbit`).
pub fn home() -> PathBuf {
    std::env::var_os("ORBIT_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_HOME))
}

/// Directory that holds the sessions.
pub fn sessions_root() -> PathBuf {
    home().join("sessions")
}

/// The directory for one session id.
/// A session id must be a single path component.
///
/// Ids arrive from three places that are not the program itself: `--session`, the manifest of
/// a bundle handed to `adopt` (which travels between nodes and is not trusted), and a
/// sub-agent's derived name. Joining `../..` onto the sessions root would escape it, and
/// `adopt` deletes the destination before writing, so an unchecked id is an arbitrary
/// directory write and a deletion — measured, before this check existed.
pub fn validate_id(id: &str) -> Result<()> {
    if id.is_empty() {
        return Err(anyhow!("a session id must not be empty"));
    }
    if id.len() > 128 {
        return Err(anyhow!("a session id must be at most 128 bytes"));
    }
    if id.contains('/') || id.contains('\\') {
        return Err(anyhow!(
            "a session id must not contain a path separator: {id:?}"
        ));
    }
    if id.contains("..") {
        return Err(anyhow!(
            "a session id must not contain \"..\": {id:?} (that would leave the sessions directory)"
        ));
    }
    if id.starts_with('.') {
        return Err(anyhow!(
            "a session id must not start with a dot: {id:?} (that names a hidden file)"
        ));
    }
    if let Some(c) = id.chars().find(|c| c.is_control()) {
        return Err(anyhow!(
            "a session id must not contain control characters (found {:?})",
            c
        ));
    }
    Ok(())
}

/// The directory for a session id that came from outside the program.
pub fn session_dir_checked(id: &str) -> Result<PathBuf> {
    validate_id(id)?;
    Ok(session_dir(id))
}

pub fn session_dir(id: &str) -> PathBuf {
    sessions_root().join(id)
}

/// A fresh session id: sortable by time, unique per process.
pub fn new_session_id() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    format!("s{now}-{}", std::process::id())
}

/// Metadata written next to the transcript; deliberately the same field names the shell
/// driver used, so old sessions keep reading correctly.
#[derive(Debug, Clone)]
pub struct Meta {
    pub session: String,
    pub task: String,
    pub turns: u64,
    pub in_tokens: u64,
    pub out_tokens: u64,
    /// Cached prompt tokens, when the provider reports them; cost depends on them.
    pub cached_tokens: u64,
    pub cost_usd: f64,
    pub status: String,
    pub summary: Option<String>,
    /// When the session was first created; it never changes on resume.
    pub started: String,
    /// When it last reached a terminal status.
    pub finished: Option<String>,
    /// Which harness (agent loop) ran it. Recorded by the host when the session starts, so
    /// a record answers "what approached this task", not only "what did it spend".
    pub harness: Option<String>,
    /// The digest of that harness's component bytes. The pin (`ORBIT_AGENT_SHA256`) is an
    /// operator's promise; this is what actually ran, and it is what an audit needs.
    pub component_sha256: Option<String>,
}

impl Meta {
    pub fn new(id: &str, task: &str) -> Self {
        Self {
            session: id.to_string(),
            task: task.to_string(),
            turns: 0,
            in_tokens: 0,
            out_tokens: 0,
            cached_tokens: 0,
            cost_usd: 0.0,
            status: "running".to_string(),
            summary: None,
            started: now_iso(),
            finished: None,
            harness: None,
            component_sha256: None,
        }
    }

    /// Read the meta of an existing session, if there is one. A resumed session keeps its
    /// start time and adds to its counters instead of overwriting them.
    pub fn load(id: &str) -> Option<Self> {
        let text = fs::read_to_string(session_dir(id).join("meta.json")).ok()?;
        let v: serde_json::Value = serde_json::from_str(&text).ok()?;
        Some(Self {
            session: v["session"].as_str().unwrap_or(id).to_string(),
            task: v["task"].as_str().unwrap_or("").to_string(),
            turns: v["turns"].as_u64().unwrap_or(0),
            in_tokens: v["in_tokens"].as_u64().unwrap_or(0),
            out_tokens: v["out_tokens"].as_u64().unwrap_or(0),
            cached_tokens: v["cached_tokens"].as_u64().unwrap_or(0),
            cost_usd: v["cost_usd"].as_f64().unwrap_or(0.0),
            status: v["status"].as_str().unwrap_or("unknown").to_string(),
            summary: v["summary"].as_str().map(|s| s.to_string()),
            started: v["started"]
                .as_str()
                .map(|s| s.to_string())
                .unwrap_or_else(now_iso),
            finished: v["finished"].as_str().map(|s| s.to_string()),
            harness: v["harness"].as_str().map(|s| s.to_string()),
            component_sha256: v["component_sha256"].as_str().map(|s| s.to_string()),
        })
    }

    pub fn write(&self, dir: &Path) -> Result<()> {
        fs::create_dir_all(dir)?;
        let value = serde_json::json!({
            "session": self.session,
            "task": self.task,
            "turns": self.turns,
            "in_tokens": self.in_tokens,
            "out_tokens": self.out_tokens,
            "cached_tokens": self.cached_tokens,
            "cost_usd": self.cost_usd,
            "status": self.status,
            "summary": self.summary,
            "started": self.started,
            "finished": self.finished,
            "harness": self.harness,
            "component_sha256": self.component_sha256,
        });
        write_atomic(&dir.join("meta.json"), value.to_string().as_bytes())
    }
}

/// Write through a temp file and rename, so a reader never sees a half file.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("tmp");
    {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all().ok();
    }
    fs::rename(&tmp, path)?;
    Ok(())
}

pub fn now_iso() -> String {
    // Seconds since the epoch is enough for an ordering stamp and needs no date crate.
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    format!("epoch:{secs}")
}

/// One session as `sessions` reports it.
pub struct SessionInfo {
    pub id: String,
    pub status: String,
    pub turns: u64,
    pub cost_usd: f64,
    pub task: String,
}

pub fn list() -> Result<Vec<SessionInfo>> {
    let root = sessions_root();
    if !root.exists() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for entry in fs::read_dir(&root)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let id = entry.file_name().to_string_lossy().to_string();
        let meta_path = entry.path().join("meta.json");
        let Ok(text) = fs::read_to_string(&meta_path) else {
            continue;
        };
        let v: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
        out.push(SessionInfo {
            id,
            status: v["status"].as_str().unwrap_or("unknown").to_string(),
            turns: v["turns"].as_u64().unwrap_or(0),
            cost_usd: v["cost_usd"].as_f64().unwrap_or(0.0),
            task: v["task"].as_str().unwrap_or("").to_string(),
        });
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(out)
}

pub fn read_meta(id: &str) -> Result<serde_json::Value> {
    let path = session_dir(id).join("meta.json");
    let text = fs::read_to_string(&path)
        .with_context(|| format!("no session {id} at {}", path.display()))?;
    Ok(serde_json::from_str(&text)?)
}

/// An exclusive lock on a session, held for the life of the run.
///
/// Two processes opening the same session used to overwrite each other's transcript and
/// fail with a confusing rename error; the lock turns that into a clear refusal.
pub struct SessionLock {
    _file: fs::File,
    path: PathBuf,
}

impl SessionLock {
    pub fn acquire(id: &str) -> Result<Self> {
        let dir = session_dir(id);
        fs::create_dir_all(&dir)?;
        let path = dir.join(".lock");
        let file = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&path)?;
        let rc = unsafe { libc::flock(std::os::unix::io::AsRawFd::as_raw_fd(&file), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            return Err(anyhow!(
                "session {id} is already open in another orbitd process ({})",
                path.display()
            ));
        }
        Ok(Self { _file: file, path })
    }
}

impl Drop for SessionLock {
    fn drop(&mut self) {
        // Closing the file releases the lock; the file itself stays as a marker.
        let _ = &self.path;
    }
}
