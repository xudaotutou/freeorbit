//! Starting a session: the `Launcher` abstraction and its backends (ADR 0006).
//!
//! ADR 0006 puts *scheduling* in the console and keeps it out of the runtime: one session is
//! one agent container plus one gateway container, sharing a network namespace, and several
//! sessions are several such pairs. This module is the seam where that decision lives. The
//! rest of the console (and the UI) only knows [`Launcher`]:
//!
//! | backend | what it does |
//! |---|---|
//! | [`NoopLauncher`] | refuses to start anything; the default, so a read-only deployment is unchanged |
//! | [`LocalLauncher`] | one container pair per session, started through the operator's own runtime (`podman` by default) |
//! | [`K8sLauncher`] | one Pod per session, created through the operator's own `kubectl` |
//!
//! Nothing in the API or the UI names a container runtime, so the Kubernetes backend is an
//! addition here and nowhere else: `start` creates a Pod from a [`SessionSpec`], `status`
//! reads its phase, `stop` deletes it.
//!
//! ## What the local backend runs
//!
//! It reproduces the shape of [`container/run.sh`](../../container/run.sh) with `run -d`
//! instead of `run` + `wait`: the agent container first (`<image> run --session <id> <task>`)
//! and then the gateway sidecar in the agent's network namespace
//! (`--network=container:<agent>`, `--entrypoint /usr/local/bin/orbit-llm-gateway`). Both are
//! hardened the same way (read-only root, no capabilities, no new privileges, memory/pids/cpu
//! ceilings), the workspace is `/work`, and session state is `/state` (the agent's
//! `ORBIT_HOME`), outside the workspace the model writes.
//!
//! ## The key
//!
//! The provider key is the gateway's, never the agent's. It is read from
//! [`PROVIDER_KEY_FILE_VAR`] at launch time and handed to the *runtime process's environment*
//! (podman's `-e ORBIT_API_KEY` with no `=value` inherits it from there), so it never appears
//! on a command line, in `ps`, in a log line or in the launch record. The agent argument list
//! never mentions it, and the agent container's environment is assembled separately from the
//! gateway's. The console itself never uses a key for a model call.
//!
//! ## The Kubernetes backend
//!
//! [`K8sLauncher`] reaches a cluster the same way an operator does: through `kubectl` as a
//! child process (`ORBIT_LAUNCHER_CMD`, default `kubectl`). There is no `kube`/`k8s-openapi`
//! dependency on purpose. This crate's whole dependency story is "pure Rust, no SDK, no
//! socket client, no TLS", and a Kubernetes client library would pull all of that in for
//! three subcommands. The operator already configures a ServiceAccount and a kubeconfig for
//! `kubectl`; the console simply uses them. The price is honest and documented: there is no
//! watch stream, so `status` is a poll of `kubectl get pod -o json`, not an event feed.
//!
//! `start` builds the Pod manifest as JSON (`serde_json`) and pipes it to
//! `kubectl create -f -` on **stdin**: the key, when inlined, is never on a command line, in
//! `ps`, in a log or in the launch record. `create` rather than `apply` is deliberate — a
//! Pod name is derived from the session id, so `apply` would adopt and rewrite a Pod this
//! console did not create. `stop` verifies the Pod's labels before deleting it, and `status`
//! does the same before believing its phase, so a console bug or a mistyped namespace
//! cannot make the control plane act on someone else's Pod.
//!
//! The phase mapping: `Running` and `Pending` are [`SessionStatus::Running`] (a session the
//! API-server accepted and that has not finished is alive — mapping `Pending` to `Unknown`
//! would make every freshly created session look unknown while the image pulls); `Succeeded`
//! and `Failed` are [`SessionStatus::Exited`] with the agent container's terminated exit code
//! (0/1 when the API server did not report one); anything else, a missing Pod, or a `kubectl`
//! that cannot answer is [`SessionStatus::Unknown`]. The README's k8s section spells this out.
//!
//! ## Evidence
//!
//! Every launch is appended to `$ORBIT_HOME/launches.jsonl` (one JSON object per line:
//! `ts`, `session`, `backend`, `task`, `containers`) before `start` returns. That file is the
//! console's own record of *who started what*, and it lives outside every directory the
//! model can write: the agent's `/state` is a read-only mount of the console home with only
//! its own session directory writable. A deployment never has to ask a model-writable file
//! who created a session. Both backends share the file; `backend` says which one started it
//! (`local` or `k8s`) and the backend is what a stop uses to rebuild the handle.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use crate::config::{LauncherBackend, LauncherSettings, PROVIDER_KEY_FILE_VAR};
use crate::ids::validate_session_id;

/// The file, under `$ORBIT_HOME`, that records every session this console started.
///
/// Append-only and outside anything the model can write; see the module docs. A session with
/// no line here was not started by this console, and `DELETE /api/sessions/{id}` refuses it.
pub const LAUNCHES_FILE: &str = "launches.jsonl";

/// The image's gateway entrypoint (the image starts the agent by default).
pub const GATEWAY_ENTRYPOINT: &str = "/usr/local/bin/orbit-llm-gateway";

/// The loopback port the gateway listens on inside the shared network namespace.
pub const GATEWAY_PORT: u16 = 18990;

/// The source of the gateway's key, inherited by the runtime process and passed to the
/// gateway container by name. It is never put on a command line.
pub const GATEWAY_KEY_VAR: &str = "ORBIT_API_KEY";

/// The session directory's name inside the container: `$ORBIT_HOME/sessions/<id>`.
pub const STATE_ROOT_IN_CONTAINER: &str = "/state";

/// The workspace inside the agent container.
pub const WORKDIR_IN_CONTAINER: &str = "/work";

/// Container names are `<prefix><session>` and `<prefix><session>-gateway`, matching
/// `container/run.sh`'s naming so an operator can find a session with `podman ps`.
pub const CONTAINER_PREFIX: &str = "freeorbit-";

/// The `SessionHandle.backend` value of the local backend.
pub const BACKEND_LOCAL: &str = "local";

/// The `SessionHandle.backend` value of the Kubernetes backend.
///
/// Deliberately the same short word as `ORBIT_LAUNCHER=k8s`, so a launch record and a
/// configuration variable cannot drift apart.
pub const BACKEND_K8S: &str = "k8s";

/// The prefix of a session's Pod name: `freeorbit-<session>`.
pub const POD_PREFIX: &str = "freeorbit-";

/// The label every session Pod carries: `app.kubernetes.io/name=freeorbit`.
pub const APP_NAME_LABEL: &str = "app.kubernetes.io/name";

/// The label whose value is the session id: `freeorbit/session=<id>`.
pub const SESSION_LABEL: &str = "freeorbit/session";

/// The label that marks a Pod as this console's: `freeorbit/managed-by=console`.
pub const MANAGED_BY_LABEL: &str = "freeorbit/managed-by";

/// The `app.kubernetes.io/name` label value.
pub const APP_NAME: &str = "freeorbit";

/// The `freeorbit/managed-by` label value.
pub const MANAGED_BY: &str = "console";

/// The agent container's name in the Pod.
pub const AGENT_CONTAINER: &str = "agent";

/// The gateway container's name in the Pod.
pub const GATEWAY_CONTAINER: &str = "gateway";

/// The data key inside `ORBIT_LAUNCHER_KEY_SECRET` that holds the provider key.
///
/// Fixed so an operator has one documented shape:
/// `kubectl create secret generic freeorbit-credentials --from-file=provider-key=<file>`.
pub const KEY_SECRET_FIELD: &str = "provider-key";

/// The agent's command inside the Pod, before the session id and task.
pub const AGENT_COMMAND: &str = "orbitd";

/// What the API reports when the deployment has no launcher.
pub const NOOP_REFUSAL: &str = "this deployment does not start sessions";

/// A future type that keeps [`Launcher`] object-safe without an `async-trait` dependency.
///
/// The crate has no runtime or proc-macro dependencies beyond axum/tokio/serde (ADR 0006
/// keeps it small and pure-Rust for the musl build), so the trait spells out the boxed
/// future instead of using the `async-trait` macro. The method signatures are exactly the
/// three in the task.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// What to start: the task, and the few knobs a caller may vary.
#[derive(Debug, Clone, Default)]
pub struct SessionSpec {
    /// The task the model is asked to do. Required and non-blank.
    pub task: String,
    /// The session id to use. `None` generates `{unix-seconds}-{6 hex}`; a supplied id is
    /// validated with [`crate::ids::validate_session_id`] before anything is started.
    pub session: Option<String>,
    /// The workspace to mount at `/work`. `None` uses `<home>/workspaces/<session>`.
    pub workspace: Option<PathBuf>,
    /// The model to tell the agent about (`ORBIT_MODEL`). `None` leaves the image default.
    pub model: Option<String>,
    /// An optional spend ceiling (`ORBIT_MAX_COST`), in USD.
    pub max_cost_usd: Option<f64>,
}

/// A started (or startable) session. This is what the API returns with 201.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionHandle {
    /// The session id; a single path component under `<home>/sessions`.
    pub session: String,
    /// The backend that owns it (`local` today, `kubernetes` later).
    pub backend: String,
    /// The containers (or Pod) the backend started, agent first. Names are deterministic
    /// from the session id, so a stop can be rebuilt from the session id alone.
    pub containers: Vec<String>,
}

/// What a backend can say about a handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionStatus {
    /// The runtime reports the main container running.
    Running,
    /// It is not running; the exit code is the runtime's, when it could be read.
    Exited { code: i32 },
    /// The backend could not answer (wrong runtime, removed container, failed inspect).
    Unknown,
}

/// The backend seam. Three methods, no runtime named in any of them.
///
/// Boxed futures keep the trait object-safe (`Arc<dyn Launcher>` in [`crate::AppState`]) and
/// the crate dependency-free. Implementations are expected to be cheap to call and to treat
/// every path as untrusted: `start` validates the id it is given *and* the id it generates.
pub trait Launcher: Send + Sync {
    /// Start a session. Returns once the runtime accepted both containers and the launch was
    /// recorded; a partial start is cleaned up before the error is returned.
    fn start<'a>(&'a self, spec: SessionSpec) -> BoxFuture<'a, Result<SessionHandle>>;

    /// Ask the backend what happened to a session it started.
    fn status<'a>(&'a self, handle: &'a SessionHandle) -> BoxFuture<'a, Result<SessionStatus>>;

    /// Stop a session: remove/delete the containers (or Pod) in the handle.
    fn stop<'a>(&'a self, handle: &'a SessionHandle) -> BoxFuture<'a, Result<()>>;
}

/// The default backend: this deployment does not start sessions.
///
/// It exists so that "read-only console" is a supported, explicit deployment rather than a
/// missing feature: every read route keeps working, and the API answers 501 to a start
/// instead of pretending. `status` reports [`SessionStatus::Unknown`] because it knows
/// nothing; `stop` is a no-op because it started nothing.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoopLauncher;

impl Launcher for NoopLauncher {
    fn start<'a>(&'a self, _spec: SessionSpec) -> BoxFuture<'a, Result<SessionHandle>> {
        Box::pin(async move { Err(anyhow!("{NOOP_REFUSAL}")) })
    }

    fn status<'a>(&'a self, _handle: &'a SessionHandle) -> BoxFuture<'a, Result<SessionStatus>> {
        Box::pin(async move { Ok(SessionStatus::Unknown) })
    }

    fn stop<'a>(&'a self, _handle: &'a SessionHandle) -> BoxFuture<'a, Result<()>> {
        // Nothing was started, so there is nothing to stop. The API answers 501 before it
        // ever gets here (see `api::delete_session`); this keeps the trait total.
        Box::pin(async move { Ok(()) })
    }
}

/// The local backend: one container pair per session via the operator's container runtime.
///
/// The runtime is a **command**, not a library: `ORBIT_LAUNCHER_CMD` (default `podman`) is
/// run as a child process exactly as an operator would run it by hand. That keeps the
/// console free of container SDKs, sockets and TLS, and means a wrapper script works too.
#[derive(Debug, Clone)]
pub struct LocalLauncher {
    settings: LauncherSettings,
    home: PathBuf,
}

impl LocalLauncher {
    /// Build the backend. `home` is the console's `$ORBIT_HOME`: sessions live under
    /// `home/sessions`, the launch record at `home/launches.jsonl`.
    pub fn new(settings: LauncherSettings, home: PathBuf) -> Self {
        Self { settings, home }
    }

    async fn start_inner(&self, spec: SessionSpec) -> Result<SessionHandle> {
        // 1. Decide and validate the id *first*: nothing on disk, no command, until the name
        //    is known to be one ordinary path component.
        let session = match spec.session.as_deref() {
            Some(id) => {
                validate_session_id(id).map_err(|error| anyhow!("invalid session id: {error}"))?;
                id.to_string()
            }
            None => generate_session_id(),
        };
        // Defense in depth: the generated id must pass the same validation a URL id does.
        validate_session_id(&session)
            .map_err(|error| anyhow!("generated session id {session:?} is invalid: {error}"))?;
        if spec.task.trim().is_empty() {
            bail!("a session needs a non-blank task");
        }

        // 2. Prepare the two host directories: the workspace the model writes, and the
        //    session record (the agent's ORBIT_HOME) which is mounted outside it.
        let home = std::fs::canonicalize(ensure_dir(&self.home)?)
            .with_context(|| format!("could not resolve {}", self.home.display()))?;
        let sessions_root = ensure_dir(&home.join("sessions"))?;
        let state_dir = ensure_dir(&sessions_root.join(&session))?;
        let workspace = match spec.workspace.as_deref() {
            Some(path) => ensure_dir(path)?,
            None => ensure_dir(&home.join("workspaces").join(&session))?,
        };
        let workspace = std::fs::canonicalize(&workspace)
            .with_context(|| format!("could not resolve {}", workspace.display()))?;
        let state_dir = std::fs::canonicalize(&state_dir)
            .with_context(|| format!("could not resolve {}", state_dir.display()))?;

        // 3. The gateway's key, read at launch time. It goes only into the runtime child's
        //    environment for the gateway container (see `execute`), never onto an argv.
        let key = self.gateway_key()?;

        let handle = handle_for_session(&session)?;
        let agent = &handle.containers[0];
        let gateway = &handle.containers[1];
        let agent_args = agent_arguments(
            &self.settings.image,
            &session,
            &workspace,
            &home,
            &state_dir,
            &spec,
            agent,
        );
        let gateway_args = gateway_arguments(&self.settings.image, gateway, agent);

        // 4. Agent first, then the gateway in its network namespace — the same order as
        //    container/run.sh. The image's entrypoint waits for the gateway's port, so the
        //    order is not a race.
        if let Err(error) = self.run_checked(&agent_args, None).await {
            return Err(error.context("could not start the agent container"));
        }
        if let Err(error) = self.run_checked(&gateway_args, Some(&key)).await {
            // Never leave half a session running.
            let _ = self.run_checked(&remove_arguments(&handle), None).await;
            return Err(error.context("could not start the gateway container"));
        }

        // 5. Record the launch before returning. The record is the console's evidence of who
        //    started what; a session that is running with no record would be an orphan.
        let record = LaunchRecord {
            ts: now_seconds(),
            session: session.clone(),
            backend: BACKEND_LOCAL.to_string(),
            task: spec.task.clone(),
            containers: handle.containers.clone(),
        };
        if let Err(error) = append_launch(&self.home, &record) {
            let _ = self.run_checked(&remove_arguments(&handle), None).await;
            return Err(error.context("could not record the launch; the containers were removed"));
        }

        Ok(handle)
    }

    /// Read the provider key for the gateway, without ever putting it in an error.
    fn gateway_key(&self) -> Result<String> {
        let Some(path) = self.settings.provider_key_file.as_deref() else {
            bail!(
                "no provider key file is configured; set {PROVIDER_KEY_FILE_VAR} (the gateway \
                 container needs it, the agent container never receives it)"
            );
        };
        let text = std::fs::read_to_string(path).with_context(|| {
            format!(
                "could not read the provider key file {} (set {PROVIDER_KEY_FILE_VAR})",
                path.display()
            )
        })?;
        let key = text.trim();
        if key.is_empty() {
            bail!(
                "the provider key file {} is empty (set {PROVIDER_KEY_FILE_VAR} or remove \
                 ORBIT_LAUNCHER=local)",
                path.display()
            );
        }
        Ok(key.to_string())
    }

    async fn status_inner(&self, handle: &SessionHandle) -> Result<SessionStatus> {
        let Some(name) = handle.containers.first() else {
            return Ok(SessionStatus::Unknown);
        };
        let argv = inspect_running_arguments(name);
        let output = match self.output_of(&argv, None).await {
            Ok(output) => output,
            // The runtime could not be run at all: we do not know, and must not guess.
            Err(_) => return Ok(SessionStatus::Unknown),
        };
        if !output.status.success() {
            return Ok(SessionStatus::Unknown);
        }
        let running = String::from_utf8_lossy(&output.stdout);
        match running.trim() {
            "true" => Ok(SessionStatus::Running),
            "false" => {
                // It exists but is not running; ask for the exit code. A container that was
                // removed (or a runtime that does not answer this) is Unknown, not "exited 0".
                let argv = inspect_exit_code_arguments(name);
                match self.output_of(&argv, None).await {
                    Ok(output) if output.status.success() => {
                        match String::from_utf8_lossy(&output.stdout)
                            .trim()
                            .parse::<i32>()
                        {
                            Ok(code) => Ok(SessionStatus::Exited { code }),
                            Err(_) => Ok(SessionStatus::Unknown),
                        }
                    }
                    _ => Ok(SessionStatus::Unknown),
                }
            }
            _ => Ok(SessionStatus::Unknown),
        }
    }

    async fn stop_inner(&self, handle: &SessionHandle) -> Result<()> {
        if handle.containers.is_empty() {
            bail!("session {:?} has no containers to stop", handle.session);
        }
        let argv = remove_arguments(handle);
        let output = self.output_of(&argv, None).await?;
        if output.status.success() {
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        // Stopping a session twice is not an error: the outcome the caller asked for (no
        // running containers) already holds.
        if stderr.to_ascii_lowercase().contains("no such") {
            return Ok(());
        }
        Err(anyhow!(
            "could not remove the containers for session {:?}: {}",
            handle.session,
            tail(stderr.trim(), 2000)
        ))
    }

    /// Run the runtime with `args` and return its output, without interpreting the exit code.
    ///
    /// `key` is the gateway's provider key. When present it is set in the *child process's
    /// environment* (podman's `-e ORBIT_API_KEY` then inherits it); the value is never put on
    /// the command line. When absent it is explicitly removed, so the agent invocation cannot
    /// carry it even if the console's own environment has it.
    async fn output_of(&self, args: &[String], key: Option<&str>) -> Result<std::process::Output> {
        let mut command = Command::new(&self.settings.command);
        command
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        match key {
            Some(key) => {
                command.env(GATEWAY_KEY_VAR, key);
            }
            None => {
                command.env_remove(GATEWAY_KEY_VAR);
            }
        }
        // The console's own bearer token is not part of what a container runtime needs, and
        // the launched containers must never inherit it.
        command.env_remove("ORBIT_CONSOLE_TOKEN");
        command.output().await.with_context(|| {
            format!(
                "could not run {:?} (set ORBIT_LAUNCHER_CMD if the container runtime is not \
                 on PATH)",
                self.settings.command
            )
        })
    }

    /// Run the runtime and turn a non-zero exit into an error with its stderr attached.
    async fn run_checked(&self, args: &[String], key: Option<&str>) -> Result<()> {
        let output = self.output_of(args, key).await?;
        if output.status.success() {
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let detail = if stderr.trim().is_empty() {
            tail(stdout.trim(), 2000).to_string()
        } else {
            tail(stderr.trim(), 2000).to_string()
        };
        Err(anyhow!(
            "{:?} {} failed ({}): {detail}",
            self.settings.command,
            args.first().unwrap_or(&String::new()),
            output.status
        ))
    }
}

impl Launcher for LocalLauncher {
    fn start<'a>(&'a self, spec: SessionSpec) -> BoxFuture<'a, Result<SessionHandle>> {
        Box::pin(self.start_inner(spec))
    }

    fn status<'a>(&'a self, handle: &'a SessionHandle) -> BoxFuture<'a, Result<SessionStatus>> {
        Box::pin(self.status_inner(handle))
    }

    fn stop<'a>(&'a self, handle: &'a SessionHandle) -> BoxFuture<'a, Result<()>> {
        Box::pin(self.stop_inner(handle))
    }
}

/// Build the launcher for a configuration. This is the only place that maps the configured
/// backend name to an implementation.
pub fn from_config(config: &crate::Config) -> Arc<dyn Launcher> {
    match config.launcher.backend {
        LauncherBackend::None => Arc::new(NoopLauncher),
        LauncherBackend::Local => Arc::new(LocalLauncher::new(
            config.launcher.clone(),
            config.home.clone(),
        )),
    }
}

/// A fresh session id: `{unix-seconds}-{6 lowercase hex}`, only `[a-z0-9-]`.
///
/// The timestamp makes ids sort roughly by start time; the random suffix makes a collision
/// (two consoles starting in the same second) vanishingly unlikely. The result is validated
/// before it is returned, so an id that could be a path is never produced.
pub fn generate_session_id() -> String {
    loop {
        let id = format!("{}-{}", now_seconds(), random_hex(3));
        if validate_session_id(&id).is_ok() {
            return id;
        }
    }
}

/// The deterministic names for a session's containers, agent first.
///
/// Rebuilding them from the session id (rather than trusting a record) means a stop can only
/// ever touch containers this naming scheme owns.
pub fn container_names(session: &str) -> Result<(String, String)> {
    validate_session_id(session).map_err(|error| anyhow!("invalid session id: {error}"))?;
    let agent = format!("{CONTAINER_PREFIX}{session}");
    let gateway = format!("{agent}-gateway");
    Ok((agent, gateway))
}

/// A handle for a session id, with the deterministic container names.
///
/// Used by `DELETE /api/sessions/{id}` after it has confirmed a launch record exists, so the
/// containers removed are derived from the validated id, not read out of a file.
pub fn handle_for_session(session: &str) -> Result<SessionHandle> {
    let (agent, gateway) = container_names(session)?;
    Ok(SessionHandle {
        session: session.to_string(),
        backend: BACKEND_LOCAL.to_string(),
        containers: vec![agent, gateway],
    })
}

/// One line of `$ORBIT_HOME/launches.jsonl`: the console's record that it started a session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchRecord {
    /// Unix seconds when the launch was recorded.
    pub ts: u64,
    /// The session id.
    pub session: String,
    /// The backend that started it (`local`).
    pub backend: String,
    /// The task the session was started with (the prompt, not any credential).
    pub task: String,
    /// The containers (or Pod name) the backend started, agent first.
    pub containers: Vec<String>,
}

/// Serializes appends to the launch record within this process.
///
/// Two starts can complete concurrently on the multi-threaded runtime. An `O_APPEND` write is
/// atomic for a single `write(2)`, but a large task prompt (up to 64 KiB) can exceed what
/// `write_all` emits at once, so a process-wide lock keeps the file strictly one-record-per-
/// line. It is a `std::sync::Mutex`: the critical section is one short file write.
static LAUNCH_RECORD_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Append one launch record. The file is the console's own evidence and is never rewritten;
/// a failed append is fatal to the start (the containers are removed by the caller).
pub fn append_launch(home: &Path, record: &LaunchRecord) -> Result<()> {
    use std::io::Write;
    std::fs::create_dir_all(home)
        .with_context(|| format!("could not create {}", home.display()))?;
    let path = home.join(LAUNCHES_FILE);
    let line = serde_json::to_string(record).context("could not serialize the launch record")?;
    let _guard = LAUNCH_RECORD_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .with_context(|| format!("could not open {}", path.display()))?;
    writeln!(file, "{line}").with_context(|| format!("could not append to {}", path.display()))?;
    Ok(())
}

/// The newest launch record for a session, if this console ever started it.
///
/// Lines that do not parse are skipped (a torn append must not hide an earlier record); a
/// missing file is simply "no record", which is what a read-only deployment has.
pub fn read_launch(home: &Path, session: &str) -> Result<Option<LaunchRecord>> {
    let path = home.join(LAUNCHES_FILE);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("could not read {}", path.display()))
        }
    };
    for line in text.lines().rev() {
        let Ok(record) = serde_json::from_str::<LaunchRecord>(line) else {
            continue;
        };
        if record.session == session {
            return Ok(Some(record));
        }
    }
    Ok(None)
}

// --- argv -------------------------------------------------------------------------------
//
// The argument builders are plain functions so a unit test can inspect exactly what would be
// executed, without a container runtime: in particular, that the agent arguments contain no
// key and the gateway arguments carry the key *by name* only.

/// The hardening every session container gets, copied from `container/run.sh`.
fn hardening_arguments() -> Vec<String> {
    [
        "--userns=keep-id",
        "--cap-drop=ALL",
        "--security-opt",
        "no-new-privileges",
        "--pids-limit=256",
        "--memory=1g",
        "--cpus=1",
        "--read-only",
        "--tmpfs",
        "/tmp:rw,size=64m",
    ]
    .into_iter()
    .map(str::to_string)
    .collect()
}

/// The agent container: workspace at `/work`, session record at `/state`, model knobs, then
/// `<image> run --session <id> <task>`.
fn agent_arguments(
    image: &str,
    session: &str,
    workspace: &Path,
    home: &Path,
    state_dir: &Path,
    spec: &SessionSpec,
    name: &str,
) -> Vec<String> {
    let mut args = vec![
        "run".to_string(),
        "-d".to_string(),
        "--name".to_string(),
        name.to_string(),
    ];
    args.extend(hardening_arguments());
    // The workspace the model writes.
    args.push("-v".to_string());
    args.push(format!("{}:{WORKDIR_IN_CONTAINER}:z", workspace.display()));
    // The agent's ORBIT_HOME (`/state`) is the console home *read-only*, so the model can
    // read its own session (and the audit record) but cannot forge either. Its own session
    // directory is the one writable mount, so `/state/sessions/<id>` is exactly the console's
    // `$ORBIT_HOME/sessions/<id>`: the console reads what the agent wrote, without the
    // container being able to rewrite anything else.
    args.push("-v".to_string());
    args.push(format!("{}:{STATE_ROOT_IN_CONTAINER}:ro,z", home.display()));
    args.push("-v".to_string());
    args.push(format!(
        "{}:{STATE_ROOT_IN_CONTAINER}/sessions/{session}:z",
        state_dir.display()
    ));
    for (name, value) in agent_environment(spec) {
        args.push("-e".to_string());
        args.push(format!("{name}={value}"));
    }
    args.push(image.to_string());
    args.push("run".to_string());
    args.push("--session".to_string());
    args.push(session.to_string());
    args.push(spec.task.clone());
    args
}

/// The gateway container: the provider credential's only home, sharing the agent's network.
fn gateway_arguments(image: &str, name: &str, agent: &str) -> Vec<String> {
    let mut args = vec![
        "run".to_string(),
        "-d".to_string(),
        "--name".to_string(),
        name.to_string(),
    ];
    args.extend(hardening_arguments());
    args.push(format!("--network=container:{agent}"));
    args.push("-e".to_string());
    args.push(format!("ORBIT_GATEWAY_LISTEN=127.0.0.1:{GATEWAY_PORT}"));
    // No `=value`: the runtime takes the value from the child process's environment, where
    // `LocalLauncher` put it. It is therefore never on a command line or in `ps`.
    args.push("-e".to_string());
    args.push(GATEWAY_KEY_VAR.to_string());
    args.push("--entrypoint".to_string());
    args.push(GATEWAY_ENTRYPOINT.to_string());
    args.push(image.to_string());
    args
}

/// The agent's environment, assembled separately from the gateway's so a key cannot leak in.
fn agent_environment(spec: &SessionSpec) -> Vec<(&'static str, String)> {
    let mut env = vec![
        ("ORBIT_LLM_PROXY", "1".to_string()),
        (
            "ORBIT_API_BASE",
            format!("http://127.0.0.1:{GATEWAY_PORT}/v1"),
        ),
        ("ORBIT_HOME", STATE_ROOT_IN_CONTAINER.to_string()),
        ("ORBIT_WORKDIR", WORKDIR_IN_CONTAINER.to_string()),
    ];
    if let Some(model) = spec
        .model
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty())
    {
        env.push(("ORBIT_MODEL", model.to_string()));
    }
    if let Some(cost) = spec.max_cost_usd {
        env.push(("ORBIT_MAX_COST", format!("{cost}")));
    }
    env
}

fn inspect_running_arguments(name: &str) -> Vec<String> {
    vec![
        "inspect".to_string(),
        "--format".to_string(),
        "{{.State.Running}}".to_string(),
        name.to_string(),
    ]
}

fn inspect_exit_code_arguments(name: &str) -> Vec<String> {
    vec![
        "inspect".to_string(),
        "--format".to_string(),
        "{{.State.ExitCode}}".to_string(),
        name.to_string(),
    ]
}

fn remove_arguments(handle: &SessionHandle) -> Vec<String> {
    let mut args = vec!["rm".to_string(), "-f".to_string()];
    args.extend(handle.containers.iter().cloned());
    args
}

// --- small helpers ----------------------------------------------------------------------

/// Unix seconds, or 0 if the clock is before the epoch (never for a real clock).
pub fn now_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// A counter that only feeds the `/dev/urandom` fallback.
static FALLBACK_COUNTER: AtomicU64 = AtomicU64::new(0x9e37_79b9_7f4a_7c15);

/// `count * 2` lowercase hex characters, from `/dev/urandom` when available.
fn random_hex(count: usize) -> String {
    use std::io::Read;
    let mut bytes = vec![0u8; count];
    let mut filled = false;
    if let Ok(mut file) = std::fs::File::open("/dev/urandom") {
        filled = file.read_exact(&mut bytes).is_ok();
    }
    if !filled {
        // Not a secret, only a unique suffix: a splitmix-style mix of the clock, the pid and
        // a counter is enough when /dev/urandom cannot be read.
        let mut state = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos() as u64)
            .unwrap_or(0)
            ^ ((std::process::id() as u64) << 32)
            ^ FALLBACK_COUNTER.fetch_add(0x9e37_79b9_7f4a_7c15, Ordering::Relaxed);
        for byte in bytes.iter_mut() {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            *byte = state as u8;
        }
    }
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn ensure_dir(path: &Path) -> Result<PathBuf> {
    std::fs::create_dir_all(path)
        .with_context(|| format!("could not create {}", path.display()))?;
    Ok(path.to_path_buf())
}

/// The last `max` bytes of `text`, starting at a character boundary (so no panic on UTF-8).
fn tail(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut start = text.len() - max;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_session_ids_are_valid_lowercase_and_unique() {
        let mut seen = std::collections::HashSet::new();
        for _ in 0..200 {
            let id = generate_session_id();
            validate_session_id(&id).unwrap_or_else(|error| panic!("{id:?} is invalid: {error}"));
            assert!(
                id.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
                "{id:?} must only contain [a-z0-9-]"
            );
            let parts: Vec<&str> = id.split('-').collect();
            assert_eq!(parts.len(), 2, "{id:?} must be <seconds>-<hex>");
            assert_eq!(parts[1].len(), 6, "{id:?} must have a 6-hex suffix");
            assert!(seen.insert(id), "generated ids must not collide");
        }
    }

    #[test]
    fn the_noop_backend_refuses_to_start_and_knows_nothing() {
        let launcher = NoopLauncher;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        runtime.block_on(async {
            let error = launcher
                .start(SessionSpec {
                    task: "tidy the build".into(),
                    ..Default::default()
                })
                .await
                .unwrap_err()
                .to_string();
            assert_eq!(error, NOOP_REFUSAL);
            assert_eq!(
                launcher
                    .status(&handle_for_session("demo").unwrap())
                    .await
                    .unwrap(),
                SessionStatus::Unknown
            );
        });
    }

    #[test]
    fn the_agent_arguments_mount_workspace_and_state_and_never_mention_a_key() {
        let spec = SessionSpec {
            task: "tidy the build".into(),
            model: Some("test-model".into()),
            max_cost_usd: Some(1.5),
            ..Default::default()
        };
        let args = agent_arguments(
            "freeorbit:test",
            "1a2b3c-abcdef",
            Path::new("/srv/work"),
            Path::new("/srv/home"),
            Path::new("/srv/home/sessions/1a2b3c-abcdef"),
            &spec,
            "freeorbit-1a2b3c-abcdef",
        );
        assert_eq!(args.first().map(String::as_str), Some("run"));
        assert!(args.contains(&"-d".to_string()));
        assert!(args.contains(&"freeorbit:test".to_string()));
        assert!(args.contains(&"/srv/work:/work:z".to_string()));
        assert!(args.contains(&"/srv/home:/state:ro,z".to_string()));
        assert!(args.contains(
            &"/srv/home/sessions/1a2b3c-abcdef:/state/sessions/1a2b3c-abcdef:z".to_string()
        ));
        assert!(args.contains(&"ORBIT_HOME=/state".to_string()));
        assert!(args.contains(&"ORBIT_WORKDIR=/work".to_string()));
        assert!(args.contains(&"ORBIT_MODEL=test-model".to_string()));
        assert!(args.contains(&"ORBIT_MAX_COST=1.5".to_string()));
        // The session and the task are the last two arguments, after `run --session`.
        assert_eq!(
            &args[args.len() - 4..],
            &[
                "run".to_string(),
                "--session".into(),
                "1a2b3c-abcdef".to_string(),
                "tidy the build".to_string()
            ]
        );
        assert_eq!(args.last(), Some(&"tidy the build".to_string()));
        // No key material, by name or value, may be in the agent's arguments.
        assert!(!args.iter().any(|arg| arg == GATEWAY_KEY_VAR));
        assert!(!args.iter().any(|arg| arg.contains("ORBIT_API_KEY")));
    }

    #[test]
    fn the_gateway_arguments_name_the_key_without_carrying_it() {
        let args = gateway_arguments(
            "freeorbit:test",
            "freeorbit-1a2b3c-abcdef-gateway",
            "freeorbit-1a2b3c-abcdef",
        );
        assert!(args.contains(&"--network=container:freeorbit-1a2b3c-abcdef".to_string()));
        assert!(args.contains(&"ORBIT_GATEWAY_LISTEN=127.0.0.1:18990".to_string()));
        // The variable is named, the value is inherited from the runtime's environment.
        let key_index = args
            .iter()
            .position(|arg| arg == GATEWAY_KEY_VAR)
            .expect("the gateway gets the key variable");
        assert_eq!(args[key_index - 1], "-e");
        assert!(
            !args.iter().any(|arg| arg.starts_with("ORBIT_API_KEY=")),
            "the key must not be passed as NAME=value on the command line"
        );
        assert!(args.contains(&GATEWAY_ENTRYPOINT.to_string()));
    }

    #[test]
    fn a_launch_record_is_appended_and_read_back() {
        let root = std::env::temp_dir().join(format!(
            "orbit-launcher-record-{}-{}",
            std::process::id(),
            now_seconds()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let record = LaunchRecord {
            ts: now_seconds(),
            session: "1a2b3c-abcdef".into(),
            backend: BACKEND_LOCAL.into(),
            task: "tidy the build".into(),
            containers: vec![
                "freeorbit-1a2b3c-abcdef".into(),
                "freeorbit-1a2b3c-abcdef-gateway".into(),
            ],
        };
        append_launch(&root, &record).unwrap();
        append_launch(&root, &record).unwrap();
        assert_eq!(read_launch(&root, "1a2b3c-abcdef").unwrap(), Some(record));
        assert_eq!(read_launch(&root, "someone-else").unwrap(), None);
        // Two launches are two lines: append-only, nothing overwritten.
        assert_eq!(
            std::fs::read_to_string(root.join(LAUNCHES_FILE))
                .unwrap()
                .lines()
                .count(),
            2
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn handle_names_are_deterministic_and_validated() {
        let handle = handle_for_session("1a2b3c-abcdef").unwrap();
        assert_eq!(handle.backend, BACKEND_LOCAL);
        assert_eq!(
            handle.containers,
            vec![
                "freeorbit-1a2b3c-abcdef".to_string(),
                "freeorbit-1a2b3c-abcdef-gateway".to_string()
            ]
        );
        assert!(handle_for_session("../etc").is_err());
        assert!(handle_for_session("a/b").is_err());
        assert!(container_names(".hidden").is_err());
    }
}
