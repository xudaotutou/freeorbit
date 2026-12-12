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

use std::collections::HashMap;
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

/// `ETXTBSY`: the binary is open for writing somewhere while we `exec` it.
///
/// Not hypothetical, and not test-only. Linux refuses `execve` on a file that any process holds
/// open for writing, so an operator upgrading `podman` or `kubectl` in place can make one launch
/// fail for no reason the console can act on. The suite reproduces it under load: one test
/// writes its fake `kubectl` while another thread's `fork` has inherited that write descriptor,
/// and until the child's own `exec` closes it (Rust opens files close-on-exec), an `exec` of the
/// same inode fails.
///
/// Waiting a few milliseconds is the right response to a transient, self-clearing condition;
/// failing the launch is not. Six attempts at 10 ms covers the window with room to spare and
/// still gives up quickly on a genuinely broken binary.
const BUSY_RETRIES: usize = 6;
const BUSY_DELAY: std::time::Duration = std::time::Duration::from_millis(10);

fn is_executable_busy(error: &std::io::Error) -> bool {
    // `ErrorKind::ExecutableFileBusy` is the name on this toolchain; the raw errno is kept as a
    // fallback so the behaviour does not depend on when that variant was stabilised.
    error.kind() == std::io::ErrorKind::ExecutableFileBusy || error.raw_os_error() == Some(26)
}

/// Spawn `command`, waiting out a transient `ETXTBSY` instead of failing the launch.
///
/// `Command` is a builder: after a failed spawn nothing was started, so retrying the same one is
/// sound (args, env and the env-removals are still in it).
async fn spawn_retrying(command: &mut Command) -> std::io::Result<tokio::process::Child> {
    let mut attempt = 0;
    loop {
        match command.spawn() {
            Ok(child) => return Ok(child),
            Err(error) if is_executable_busy(&error) && attempt + 1 < BUSY_RETRIES => {
                attempt += 1;
                tokio::time::sleep(BUSY_DELAY).await;
            }
            Err(error) => return Err(error),
        }
    }
}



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

/// The environment variable the gateway records as a usage-ledger line's optional `owner`.
///
/// The console sets it per session (local: a container environment entry; k8s: the gateway
/// container's `env`), so the gateway's authoritative ledger can attribute spend to the person
/// who asked for the session. The variable name is the contract another component writes; it
/// is named once here and referenced from both backends.
pub const LEDGER_OWNER_VAR: &str = "ORBIT_LEDGER_OWNER";

/// The console's per-session ownership metadata: `$ORBIT_HOME/sessions/<id>/owner`.
///
/// Written once, never overwritten (see [`write_owner_if_absent`]). It is a convenience for
/// other tools and for an operator looking at a session; the **authoritative** ownership is
/// the append-only launch record, because this file lives in the directory the launched agent
/// can write (its own session directory is mounted writable at `/state/sessions/<id>`), while
/// `launches.jsonl` lives outside every writable mount.
pub const OWNER_FILE: &str = "owner";

/// The session directory's name inside the container: `$ORBIT_HOME/sessions/<id>`.
pub const STATE_ROOT_IN_CONTAINER: &str = "/state";

/// The workspace inside the agent container.
pub const WORKDIR_IN_CONTAINER: &str = "/work";

/// The person's side of a conversation, inside the agent container.
///
/// Mounted **read-only**: the session may read what a person said and must not be able to
/// write it. Both launchers set `ORBIT_HUMAN_DIR` to this path, so the host reads the human
/// channel from here instead of falling back to `<session>/human/inbox.jsonl` — which lives
/// in the one directory the model can write (it has to, to keep the transcript). That
/// fallback is how the forgery hole came back through the launcher path.
pub const HUMAN_ROOT_IN_CONTAINER: &str = "/human";

/// Where the console keeps each session's human channel on the console's own filesystem.
pub const HUMAN_ROOT_DIR: &str = "human";

/// Append one line to a session's human channel, creating the directory if the launch did.
///
/// One message is one line (the inbox is line-oriented), and the file is opened for appending:
/// a console restart must never truncate a conversation.
pub fn append_human(dir: &Path, text: &str) -> Result<()> {
    ensure_dir(dir)?;
    let path = dir.join("inbox.jsonl");
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .with_context(|| format!("could not open {}", path.display()))?;
    use std::io::Write;
    writeln!(file, "{text}").with_context(|| format!("could not append to {}", path.display()))?;
    Ok(())
}

/// The host directory of one session's human channel: `<home>/human/<session>`.
///
/// One definition for both backends and for the API that writes messages, so the reader and
/// the writer cannot disagree about where a person's words live.
pub fn human_dir(home: &Path, session: &str) -> PathBuf {
    home.join(HUMAN_ROOT_DIR).join(session)
}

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
    /// The authenticated owner the session was started for. Recorded in the launch record
    /// (authoritative) and in `<session>/owner` (convenience), and passed to the gateway as
    /// `ORBIT_LEDGER_OWNER` so its ledger can attribute spend. `None` means the console did not
    /// authenticate a caller (every API start has one; a direct launcher call in a test may
    /// not).
    pub owner: Option<String>,
}

/// A started (or startable) session. This is what the API returns with 201.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionHandle {
    /// The session id; a single path component under `<home>/sessions`.
    pub session: String,
    /// The backend that owns it (`local`, or `k8s` for a session Pod).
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

        // 2a. The two directories the agent mounts: the person's side (read-only) and the
        //     workspace copy (writable, but outside the session record).
        let human = ensure_dir(&human_dir(&home, &session))?;
        let ephemeral = ensure_dir(&home.join("ephemeral").join(&session))?;

        // 2b. The console's ownership metadata. Written before anything runs so a launch that
        //     fails halfway still says whose session directory it is; never overwritten, so a
        //     retry cannot change the owner of an existing record.
        if let Some(owner) = spec.owner.as_deref() {
            write_owner_if_absent(&state_dir, owner)?;
        }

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
            &human,
            &ephemeral,
            &spec,
            agent,
        );
        let gateway_args =
            gateway_arguments(&self.settings.image, gateway, agent, spec.owner.as_deref());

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
            owner: spec.owner.clone(),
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
        let child = spawn_retrying(&mut command).await.with_context(|| {
            format!(
                "could not run {:?} (set ORBIT_LAUNCHER_CMD if the container runtime is not \
                 on PATH)",
                self.settings.command
            )
        })?;
        child
            .wait_with_output()
            .await
            .context("could not wait for the container runtime to finish")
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

/// Where a session Pod's gateway finds its provider key.
///
/// `Inline` is the launch-time value read from `ORBIT_PROVIDER_KEY_FILE`: the console builds
/// it into the Pod spec and sends that spec on `kubectl`'s **stdin**. `Secret` is a reference
/// to an existing Secret; the console never reads the key at all. The second form wins when
/// both are configured (see [`K8sLauncher::gateway_key_source`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GatewayKeySource {
    /// The key's contents, for the gateway container's `env` in the Pod spec.
    Inline(String),
    /// The name of an existing Secret (data key [`KEY_SECRET_FIELD`]).
    Secret(String),
}

/// The Kubernetes backend: one Pod per session, created through `kubectl`.
///
/// `kubectl` is a **command**, not a library: `ORBIT_LAUNCHER_CMD` (default `kubectl`) is run
/// as a child process exactly as an operator would run it by hand, using the kubeconfig and
/// ServiceAccount the operator already configured. That keeps the console free of a
/// Kubernetes SDK, a TLS stack and a watch connection. The cost is that `status` is a poll of
/// `kubectl get pod -o json` rather than an event stream; see the module docs and the README.
#[derive(Debug, Clone)]
pub struct K8sLauncher {
    settings: LauncherSettings,
    home: PathBuf,
}

impl K8sLauncher {
    /// Validate the Kubernetes-specific settings and that the `kubectl` command exists.
    ///
    /// Validation happens at **startup**, not at the first launch: a deployment that says
    /// `ORBIT_LAUNCHER=k8s` with no `kubectl` on `PATH` is a configuration error, and finding
    /// it when the console comes up is far cheaper than finding it on the first request.
    pub fn new(settings: LauncherSettings, home: PathBuf) -> Result<Self> {
        if !matches!(
            settings.image_pull_policy.as_str(),
            "Always" | "IfNotPresent" | "Never"
        ) {
            bail!(
                "ORBIT_LAUNCHER_PULL_POLICY must be Always, IfNotPresent or Never, got {:?}",
                settings.image_pull_policy
            );
        }
        if let Some(namespace) = settings.namespace.as_deref() {
            if !valid_dns1123_label(namespace) {
                bail!(
                    "ORBIT_LAUNCHER_NAMESPACE {namespace:?} is not a valid Kubernetes \
                     namespace name (lowercase DNS-1123 label)"
                );
            }
        }
        if let Some(secret) = settings.key_secret.as_deref() {
            if !valid_dns1123_subdomain(secret) {
                bail!(
                    "ORBIT_LAUNCHER_KEY_SECRET {secret:?} is not a valid Kubernetes Secret \
                     name (a lowercase DNS-1123 subdomain)"
                );
            }
        }
        for (variable, value) in [
            (
                "ORBIT_LAUNCHER_SKILLS_CONFIGMAP",
                &settings.skills_config_map,
            ),
            ("ORBIT_LAUNCHER_MCP_CONFIGMAP", &settings.mcp_config_map),
        ] {
            if let Some(value) = value.as_deref() {
                if !valid_dns1123_subdomain(value) {
                    bail!(
                        "{variable} {value:?} is not a valid Kubernetes ConfigMap name (a \
                         lowercase DNS-1123 subdomain)"
                    );
                }
            }
        }
        if settings.provider_key_file.is_none() && settings.key_secret.is_none() {
            bail!(
                "ORBIT_LAUNCHER=k8s needs either {PROVIDER_KEY_FILE_VAR} (inlined into the \
                 Pod spec at launch time) or ORBIT_LAUNCHER_KEY_SECRET (referenced by the \
                 Pod and never read by the console); neither is configured"
            );
        }
        if !command_available(&settings.command) {
            bail!(
                "ORBIT_LAUNCHER=k8s needs `kubectl`, but {:?} is not an executable on PATH.\n\n\
                 Set ORBIT_LAUNCHER_CMD to the kubectl binary (or a wrapper that sets \
                 KUBECONFIG), and make sure the console's ServiceAccount may create, get and \
                 delete Pods in its namespace. The console only ever runs `kubectl` as a \
                 child process; it has no Kubernetes client library.",
                settings.command
            );
        }
        Ok(Self { settings, home })
    }

    /// The key source for a launch, at launch time. A configured Secret wins over a file.
    fn gateway_key_source(&self) -> Result<GatewayKeySource> {
        if let Some(secret) = self.settings.key_secret.as_deref() {
            return Ok(GatewayKeySource::Secret(secret.to_string()));
        }
        let Some(path) = self.settings.provider_key_file.as_deref() else {
            bail!(
                "no provider key source is configured for ORBIT_LAUNCHER=k8s; set \
                 {PROVIDER_KEY_FILE_VAR} or ORBIT_LAUNCHER_KEY_SECRET"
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
                "the provider key file {} is empty (set {PROVIDER_KEY_FILE_VAR} or use \
                 ORBIT_LAUNCHER_KEY_SECRET)",
                path.display()
            );
        }
        Ok(GatewayKeySource::Inline(key.to_string()))
    }

    /// `kubectl <args>`, with the configured namespace when there is one.
    fn kubectl_arguments(&self, args: &[&str]) -> Vec<String> {
        let mut argv = Vec::with_capacity(args.len() + 2);
        if let Some(namespace) = self.settings.namespace.as_deref() {
            argv.push("--namespace".to_string());
            argv.push(namespace.to_string());
        }
        argv.extend(args.iter().map(|arg| (*arg).to_string()));
        argv
    }

    /// Run `kubectl` with `args`, feeding `stdin` when present, and return its output.
    ///
    /// The console's own bearer token and the gateway key are removed from the child
    /// environment: neither belongs to a Kubernetes API call. The Pod manifest (and with it
    /// an inlined key) travels on stdin only, never on an argv.
    async fn output_of(
        &self,
        args: &[String],
        stdin: Option<Vec<u8>>,
    ) -> Result<std::process::Output> {
        let mut command = Command::new(&self.settings.command);
        command
            .args(args)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .stdin(if stdin.is_some() {
                std::process::Stdio::piped()
            } else {
                std::process::Stdio::null()
            });
        command.env_remove(GATEWAY_KEY_VAR);
        command.env_remove("ORBIT_CONSOLE_TOKEN");
        // If writing the manifest fails, do not leave a half-fed `kubectl` behind.
        command.kill_on_drop(true);
        let mut child = spawn_retrying(&mut command).await.with_context(|| {
            format!(
                "could not run {:?} (set ORBIT_LAUNCHER_CMD if kubectl is not on PATH)",
                self.settings.command
            )
        })?;
        if let Some(input) = stdin {
            let mut pipe = child
                .stdin
                .take()
                .ok_or_else(|| anyhow!("kubectl's stdin was not piped"))?;
            pipe.write_all(&input)
                .await
                .context("could not write the Pod manifest to kubectl's stdin")?;
            // Dropping the pipe closes it, so kubectl sees EOF and creates the Pod.
            drop(pipe);
        }
        child
            .wait_with_output()
            .await
            .context("could not wait for kubectl to finish")
    }

    /// Run `kubectl`, turning a non-zero exit into an error with its stderr attached.
    async fn run_checked(&self, args: &[String], stdin: Option<Vec<u8>>) -> Result<()> {
        let output = self.output_of(args, stdin).await?;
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
            args.first().map(String::as_str).unwrap_or(""),
            output.status
        ))
    }

    async fn start_inner(&self, spec: SessionSpec) -> Result<SessionHandle> {
        // 1. The id first: no Pod name, no command, until the id is one ordinary component.
        let session = match spec.session.as_deref() {
            Some(id) => {
                validate_session_id(id).map_err(|error| anyhow!("invalid session id: {error}"))?;
                id.to_string()
            }
            None => generate_session_id(),
        };
        validate_session_id(&session)
            .map_err(|error| anyhow!("generated session id {session:?} is invalid: {error}"))?;
        if spec.task.trim().is_empty() {
            bail!("a session needs a non-blank task");
        }

        // 2. The key source and the manifest. A Secret reference means the key is never read.
        let key = self.gateway_key_source()?;
        let manifest = pod_manifest(&self.settings, &session, &spec, &key)?;
        let payload = serde_json::to_vec(&manifest)
            .context("could not serialize the Pod manifest as JSON")?;
        let handle = handle_for_backend(&session, BACKEND_K8S)?;
        let pod = handle
            .containers
            .first()
            .cloned()
            .ok_or_else(|| anyhow!("internal: a k8s handle has no Pod name"))?;

        // 3. `kubectl create`, not `apply`: a derived name plus `apply` would adopt a Pod the
        //    console did not create. `create` refuses an existing object instead.
        let args = self.kubectl_arguments(&["create", "-f", "-"]);
        if let Err(error) = self.run_checked(&args, Some(payload)).await {
            return Err(error.context(format!(
                "could not create Pod {pod:?} for session {session:?}"
            )));
        }

        // 4. Record the launch before returning; if that fails, remove the Pod we just made
        //    so a running session is never an orphan without console evidence.
        let record = LaunchRecord {
            ts: now_seconds(),
            session: session.clone(),
            backend: BACKEND_K8S.to_string(),
            task: spec.task.clone(),
            containers: handle.containers.clone(),
            owner: spec.owner.clone(),
        };
        if let Err(error) = append_launch(&self.home, &record) {
            let _ = self.delete_pod_raw(&pod).await;
            return Err(error.context("could not record the launch; the Pod was deleted"));
        }
        Ok(handle)
    }

    async fn status_inner(&self, handle: &SessionHandle) -> Result<SessionStatus> {
        let pod = expected_pod_name(handle)?;
        let args = self.kubectl_arguments(&["get", "pod", &pod, "-o", "json"]);
        let output = match self.output_of(&args, None).await {
            Ok(output) => output,
            // kubectl itself could not run: we do not know, and must not guess.
            Err(_) => return Ok(SessionStatus::Unknown),
        };
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if is_not_found(&stderr) {
                // The Pod is gone; the session it ran no longer exists.
                return Ok(SessionStatus::Unknown);
            }
            bail!(
                "could not read Pod {pod:?} for session {:?}: {}",
                handle.session,
                tail(stderr.trim(), 2000)
            );
        }
        let Ok(value) = serde_json::from_slice::<Value>(&output.stdout) else {
            return Ok(SessionStatus::Unknown);
        };
        // Never believe a Pod this console does not own (see the README's label rule).
        verify_managed_pod(&value, &handle.session, &pod)?;
        Ok(status_from_pod(&value))
    }

    async fn stop_inner(&self, handle: &SessionHandle) -> Result<()> {
        let pod = expected_pod_name(handle)?;
        // Read before deleting: the label check is what keeps a mistyped namespace or a
        // console bug from deleting another controller's Pod.
        match self.fetch_managed_pod(&handle.session, &pod).await? {
            None => return Ok(()), // already gone: stopping twice is not an error
            Some(_) => {}
        }
        let args = self.kubectl_arguments(&["delete", "pod", &pod, "--grace-period=5"]);
        let output = self.output_of(&args, None).await?;
        if output.status.success() {
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        if is_not_found(&stderr) {
            // Raced with something else deleting it; the outcome asked for already holds.
            return Ok(());
        }
        Err(anyhow!(
            "could not delete Pod {pod:?} for session {:?}: {}",
            handle.session,
            tail(stderr.trim(), 2000)
        ))
    }

    /// The Pod, if it exists, after proving it is one this console created.
    async fn fetch_managed_pod(&self, session: &str, pod: &str) -> Result<Option<Value>> {
        let args = self.kubectl_arguments(&["get", "pod", pod, "-o", "json"]);
        let output = self.output_of(&args, None).await?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if is_not_found(&stderr) {
                return Ok(None);
            }
            bail!(
                "could not read Pod {pod:?} for session {session:?}: {}",
                tail(stderr.trim(), 2000)
            );
        }
        let value: Value = serde_json::from_slice(&output.stdout)
            .with_context(|| format!("kubectl returned invalid JSON for Pod {pod:?}"))?;
        verify_managed_pod(&value, session, pod)?;
        Ok(Some(value))
    }

    /// Delete a Pod this launcher just created (the launch record could not be written).
    async fn delete_pod_raw(&self, pod: &str) -> Result<()> {
        let args = self.kubectl_arguments(&["delete", "pod", pod, "--grace-period=5"]);
        self.run_checked(&args, None).await
    }
}

impl Launcher for K8sLauncher {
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

// --- the session Pod manifest -------------------------------------------------------------

/// Build the Pod spec a session runs as: agent container first, gateway sidecar second.
///
/// Plain JSON, because that is what `kubectl create -f -` accepts and what `serde_json`
/// produces; no YAML writer and no Kubernetes SDK are involved. The shape follows
/// [`deploy/kubernetes.yaml`](../../deploy/kubernetes.yaml): the two containers share the
/// Pod's network namespace (so the agent reaches the gateway on `127.0.0.1` and has no
/// address of its own), the workspace and the session record are separate `emptyDir`
/// volumes, and the provider key is in the **gateway** container's environment only.
pub fn pod_manifest(
    settings: &LauncherSettings,
    session: &str,
    spec: &SessionSpec,
    key: &GatewayKeySource,
) -> Result<Value> {
    validate_session_id(session).map_err(|error| anyhow!("invalid session id: {error}"))?;
    let pod = pod_name(session)?;
    let session_label = session_label_value(session)?;

    let gateway_key = match key {
        GatewayKeySource::Inline(value) => json!({
            "name": GATEWAY_KEY_VAR,
            "value": value,
        }),
        GatewayKeySource::Secret(name) => json!({
            "name": GATEWAY_KEY_VAR,
            "valueFrom": {
                "secretKeyRef": { "name": name, "key": KEY_SECRET_FIELD }
            }
        }),
    };

    let mut gateway_env = vec![gateway_key];
    gateway_env.extend([
        env_pair("ORBIT_GATEWAY_LISTEN", format!("127.0.0.1:{GATEWAY_PORT}")),
        // The agent writes this file when the session ends and the gateway leaves with it.
        env_pair("ORBIT_GATEWAY_EXIT_FILE", "/session/agent.done"),
        // The authoritative usage ledger: written here, never mounted into the agent.
        env_pair("ORBIT_AUDIT_FILE", "/audit/usage.jsonl"),
    ]);
    // Attribution for the ledger, on the gateway only: the agent has no business knowing who
    // pays for the session (and it is not its credential anyway).
    if let Some(owner) = spec.owner.as_deref() {
        gateway_env.push(env_pair(LEDGER_OWNER_VAR, owner.to_string()));
    }

    let mut agent_env = vec![
        env_pair("ORBIT_LLM_PROXY", "1".to_string()),
        env_pair(
            "ORBIT_API_BASE",
            format!("http://127.0.0.1:{GATEWAY_PORT}/v1"),
        ),
        env_pair("ORBIT_HOME", STATE_ROOT_IN_CONTAINER.to_string()),
        env_pair("ORBIT_WORKDIR", WORKDIR_IN_CONTAINER.to_string()),
        env_pair("ORBIT_SKILLS", "/skills".to_string()),
        env_pair("ORBIT_MCP_CATALOG", "/mcp/catalog.json".to_string()),
        env_pair("ORBIT_DONE_FILE", "/session/agent.done".to_string()),
        // The workspace below is a read-only seed; the session works on a copy in `/state`.
        env_pair("ORBIT_EPHEMERAL", "1".to_string()),
        // The person's side, read-only. Nothing mounts it writable, so a Pod's human channel
        // cannot be written by the session even if it finds the path.
        env_pair("ORBIT_HUMAN_DIR", HUMAN_ROOT_IN_CONTAINER.to_string()),
    ];
    if let Some(model) = spec
        .model
        .as_deref()
        .map(str::trim)
        .filter(|model| !model.is_empty())
    {
        agent_env.push(env_pair("ORBIT_MODEL", model.to_string()));
    }
    if let Some(cost) = spec.max_cost_usd {
        agent_env.push(env_pair("ORBIT_MAX_COST", format!("{cost}")));
    }

    let session_security = container_security_context();
    let agent = json!({
        "name": AGENT_CONTAINER,
        "image": settings.image,
        "imagePullPolicy": settings.image_pull_policy,
        // The image entrypoint is bypassed on purpose: the command is exactly the runtime
        // invocation, so there is no shell in between (see the README's k8s section).
        "command": [AGENT_COMMAND, "run", "--session", session, spec.task],
        "env": agent_env,
        "securityContext": session_security.clone(),
        "resources": {
            "requests": { "cpu": settings.cpu_request, "memory": settings.memory_request },
            "limits": { "cpu": settings.cpu_limit, "memory": settings.memory_limit },
        },
        "volumeMounts": [
            // A seed, not the workspace: the session copies it and works on the copy.
            { "name": "workspace", "mountPath": WORKDIR_IN_CONTAINER, "readOnly": true },
            { "name": "state", "mountPath": STATE_ROOT_IN_CONTAINER },
            { "name": "human", "mountPath": HUMAN_ROOT_IN_CONTAINER, "readOnly": true },
            { "name": "tmp", "mountPath": "/tmp" },
            { "name": "session", "mountPath": "/session" },
            { "name": "skills", "mountPath": "/skills", "readOnly": true },
            { "name": "mcp", "mountPath": "/mcp", "readOnly": true },
        ],
    });

    let gateway = json!({
        "name": GATEWAY_CONTAINER,
        "image": settings.image,
        "imagePullPolicy": settings.image_pull_policy,
        "command": [GATEWAY_ENTRYPOINT],
        "env": gateway_env,
        "securityContext": session_security,
        "resources": {
            "requests": { "cpu": "50m", "memory": "32Mi" },
            "limits": { "cpu": "250m", "memory": "128Mi" },
        },
        "volumeMounts": [
            { "name": "tmp", "mountPath": "/tmp" },
            { "name": "session", "mountPath": "/session" },
            { "name": "audit", "mountPath": "/audit" },
        ],
    });

    let mut volumes = vec![
        json!({ "name": "workspace", "emptyDir": {} }),
        // The session record on a volume of its own: the model's commands cannot rewrite it.
        // A PersistentVolumeClaim keeps it after the Pod (and lets the console read it); an
        // emptyDir dies with the Pod, which is fine only when nobody needs the record again.
        durable_volume("state", settings.state_pvc.as_deref()),
        json!({ "name": "tmp", "emptyDir": {} }),
        // The two containers' handshake, not part of the workspace.
        json!({ "name": "session", "emptyDir": {} }),
        // The usage ledger, writable by the gateway and never mounted into the agent. With a
        // claim it outlives the Pod; without one, the "authoritative" spend record dies with
        // the session it describes — which is exactly what a shared claim is for.
        durable_volume("audit", settings.audit_pvc.as_deref()),
        // The person's side. Read-only where it is mounted, so nothing inside the Pod can
        // write it; a console that needs to talk to a Pod session needs a claim it can see.
        json!({ "name": "human", "emptyDir": {} }),
    ];
    volumes.push(read_only_volume(
        "skills",
        settings.skills_config_map.as_deref(),
    ));
    volumes.push(read_only_volume("mcp", settings.mcp_config_map.as_deref()));

    Ok(json!({
        "apiVersion": "v1",
        "kind": "Pod",
        "metadata": {
            "name": pod,
            "labels": {
                APP_NAME_LABEL: APP_NAME,
                SESSION_LABEL: session_label,
                MANAGED_BY_LABEL: MANAGED_BY,
            },
        },
        "spec": {
            // A one-shot Pod: the agent's exit is the session's end.
            "restartPolicy": "Never",
            // The containers share the Pod's network namespace (as required) but not its
            // process namespace: the gateway must not see the agent's processes.
            "shareProcessNamespace": false,
            // Session Pods never talk to the Kubernetes API.
            "automountServiceAccountToken": false,
            "securityContext": {
                "runAsNonRoot": true,
                "runAsUser": 1000,
                "runAsGroup": 1000,
                // emptyDir volumes are handed to this group, so uid 1000 can write.
                "fsGroup": 1000,
                "seccompProfile": { "type": "RuntimeDefault" },
            },
            "containers": [agent, gateway],
            "volumes": volumes,
        },
    }))
}

/// The hardening every session container gets, in Kubernetes terms.
fn container_security_context() -> Value {
    json!({
        "runAsNonRoot": true,
        "runAsUser": 1000,
        "allowPrivilegeEscalation": false,
        "readOnlyRootFilesystem": true,
        "capabilities": { "drop": ["ALL"] },
        "seccompProfile": { "type": "RuntimeDefault" },
    })
}

/// One environment variable as Kubernetes spells it.
fn env_pair(name: &str, value: impl Into<String>) -> Value {
    json!({ "name": name, "value": value.into() })
}

/// A volume that survives the Pod when a claim is configured, and an `emptyDir` otherwise.
fn durable_volume(name: &str, claim: Option<&str>) -> Value {
    match claim {
        Some(claim) => json!({
            "name": name,
            "persistentVolumeClaim": { "claimName": claim },
        }),
        None => json!({ "name": name, "emptyDir": {} }),
    }
}

/// A read-only volume for discovery data: a ConfigMap when one is configured, else empty.
fn read_only_volume(name: &str, config_map: Option<&str>) -> Value {
    match config_map {
        Some(config_map) => json!({
            "name": name,
            "configMap": { "name": config_map },
        }),
        None => json!({ "name": name, "emptyDir": {} }),
    }
}

// --- Pod names and the ownership labels ---------------------------------------------------

/// The Pod name for a session: `freeorbit-<session>`, a legal DNS-1123 label.
///
/// A session id is only required to be one path component, which is wider than DNS-1123:
/// it may contain `_`, uppercase or a space. The Pod name (and the `freeorbit/session` label
/// value) therefore lowercases it and replaces every other character with `-`. A name that
/// would exceed the 63-character label limit keeps a readable prefix plus a stable hash of
/// the full id, so the mapping is deterministic and collisions need a hash collision, not
/// just a shared prefix. `stop`/`status` rebuild the name from the session id the same way,
/// so they can never address a Pod this scheme did not name.
pub fn pod_name(session: &str) -> Result<String> {
    validate_session_id(session).map_err(|error| anyhow!("invalid session id: {error}"))?;
    let room = 63 - POD_PREFIX.len();
    Ok(format!("{POD_PREFIX}{}", dns_escape(session, room)))
}

/// The `freeorbit/session` label value for a session (DNS-1123-safe, like the Pod name).
pub fn session_label_value(session: &str) -> Result<String> {
    validate_session_id(session).map_err(|error| anyhow!("invalid session id: {error}"))?;
    Ok(dns_escape(session, 63))
}

/// Lowercase, keep `[a-z0-9]`, turn everything else into `-`, trim, cap at `max` with a
/// stable hash suffix. ASCII in, ASCII out, so truncation is always on a character boundary.
fn dns_escape(value: &str, max: usize) -> String {
    let mut out = String::with_capacity(value.len());
    for character in value.chars() {
        let lowered = character.to_ascii_lowercase();
        if lowered.is_ascii_lowercase() || lowered.is_ascii_digit() {
            out.push(lowered);
        } else {
            out.push('-');
        }
    }
    while out.starts_with('-') {
        out.remove(0);
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        out.push_str("session");
    }
    if out.len() > max {
        let digest = stable_hash_hex(value);
        let keep = max.saturating_sub(digest.len() + 1).max(1);
        out.truncate(keep);
        while out.ends_with('-') {
            out.pop();
        }
        out.push('-');
        out.push_str(&digest);
    }
    out
}

/// 8 lowercase hex characters from a stable (FNV-1a) hash of the whole id.
///
/// Deliberately not `DefaultHasher`: its output is allowed to change between Rust releases,
/// and a Pod name must be rebuildable by every later build of the console.
fn stable_hash_hex(value: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in value.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}").chars().take(8).collect()
}

/// A Kubernetes DNS-1123 label: lowercase alphanumerics and `-`, alphanumeric at both ends,
/// at most 63 characters.
fn valid_dns1123_label(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 63
        && name.starts_with(|character: char| character.is_ascii_alphanumeric())
        && name.ends_with(|character: char| character.is_ascii_alphanumeric())
        && name.chars().all(|character| {
            character.is_ascii_lowercase() || character.is_ascii_digit() || character == '-'
        })
}

/// A Kubernetes DNS-1123 subdomain: dot-separated labels.
fn valid_dns1123_subdomain(name: &str) -> bool {
    !name.is_empty() && name.len() <= 253 && name.split('.').all(valid_dns1123_label)
}

/// Is `command` an executable file, checked the way `execvp` would look for it.
fn command_available(command: &str) -> bool {
    let candidate = Path::new(command);
    if command.contains(std::path::MAIN_SEPARATOR) || command.contains('/') {
        return is_executable_file(candidate);
    }
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path)
        .map(|directory| directory.join(command))
        .any(|candidate| is_executable_file(&candidate))
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// The Pod a handle names, after checking it is exactly the one this session derives.
fn expected_pod_name(handle: &SessionHandle) -> Result<String> {
    if handle.backend != BACKEND_K8S {
        bail!(
            "session {:?} was started by backend {:?}, not {BACKEND_K8S}; refusing to treat \
             it as a Pod",
            handle.session,
            handle.backend
        );
    }
    let expected = pod_name(&handle.session)?;
    match handle.containers.first() {
        Some(name) if name == &expected => Ok(expected),
        Some(other) => bail!(
            "the handle names Pod {other:?}, but session {:?} can only own {expected:?}; \
             refusing to act on a Pod this scheme did not name",
            handle.session
        ),
        None => bail!("session {:?} has no Pod to act on", handle.session),
    }
}

/// Refuse to act on a Pod that does not carry all three of this console's labels.
///
/// This is defense in depth, not a security boundary: an operator who may create Pods in the
/// namespace could forge labels too. What it does buy is that a console bug, a stale record
/// or a mistyped namespace cannot delete a Pod some other controller owns — the common
/// accident, and the one a control plane must not cause.
fn verify_managed_pod(pod: &Value, session: &str, expected_pod: &str) -> Result<()> {
    let name = pod["metadata"]["name"].as_str().unwrap_or("");
    if name != expected_pod {
        bail!(
            "refusing to act on Pod {name:?}: the handle expects {expected_pod:?} for \
             session {session:?}"
        );
    }
    let expected_session = session_label_value(session)?;
    let labels = pod["metadata"]["labels"].as_object();
    let owned = labels
        .map(|labels| {
            labels.get(APP_NAME_LABEL).and_then(Value::as_str) == Some(APP_NAME)
                && labels.get(MANAGED_BY_LABEL).and_then(Value::as_str) == Some(MANAGED_BY)
                && labels.get(SESSION_LABEL).and_then(Value::as_str) == Some(&expected_session)
        })
        .unwrap_or(false);
    if !owned {
        bail!(
            "refusing to act on Pod {name:?}: it does not carry this console's labels \
             ({APP_NAME_LABEL}={APP_NAME}, {MANAGED_BY_LABEL}={MANAGED_BY}, \
             {SESSION_LABEL}={expected_session}); a Pod another controller owns is not ours \
             to stop"
        );
    }
    Ok(())
}

/// Map a Pod object to the console's three-valued status vocabulary.
///
/// `Pending` counts as running: the API server accepted the session and nothing has ended
/// yet (the image may still be pulling). `Succeeded`/`Failed` carry the **agent** container's
/// terminated exit code, falling back to 0/1 because a Pod phase without a container status
/// is still evidence that the session ended. Everything else is `Unknown`.
fn status_from_pod(pod: &Value) -> SessionStatus {
    let phase = pod["status"]["phase"].as_str().unwrap_or("");
    match phase {
        "Pending" | "Running" => SessionStatus::Running,
        "Succeeded" => SessionStatus::Exited {
            code: terminated_exit_code(pod, AGENT_CONTAINER).unwrap_or(0),
        },
        "Failed" => SessionStatus::Exited {
            code: terminated_exit_code(pod, AGENT_CONTAINER).unwrap_or(1),
        },
        _ => SessionStatus::Unknown,
    }
}

/// The exit code of a terminated container in a Pod object, if the API server reported one.
fn terminated_exit_code(pod: &Value, container: &str) -> Option<i32> {
    pod["status"]["containerStatuses"]
        .as_array()?
        .iter()
        .find(|status| status["name"].as_str() == Some(container))?["state"]["terminated"]
        ["exitCode"]
        .as_i64()
        .map(|code| code as i32)
}

/// `kubectl`'s "no such object" error, which is "already gone", not a failure.
fn is_not_found(stderr: &str) -> bool {
    let lowered = stderr.to_ascii_lowercase();
    lowered.contains("notfound") || lowered.contains("not found")
}

/// Build the launcher for a configuration. This is the only place that maps the configured
/// backend name to an implementation.
///
/// Fallible for `k8s` only: that backend checks at startup that its `kubectl` exists and that
/// the Kubernetes-specific settings are well formed. Refusing to start is better than a
/// console that comes up and answers 500 to the first launch.
pub fn from_config(config: &crate::Config) -> Result<Arc<dyn Launcher>> {
    Ok(match config.launcher.backend {
        LauncherBackend::None => Arc::new(NoopLauncher),
        LauncherBackend::Local => Arc::new(LocalLauncher::new(
            config.launcher.clone(),
            config.home.clone(),
        )),
        LauncherBackend::K8s => Arc::new(K8sLauncher::new(
            config.launcher.clone(),
            config.home.clone(),
        )?),
    })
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

/// A handle rebuilt for the backend that recorded the launch.
///
/// `DELETE /api/sessions/{id}` reads the backend from `launches.jsonl` and asks this for the
/// handle, so a Kubernetes session gets its Pod name and a local session its container
/// names. The names are always derived from the validated id, never read out of the record:
/// a tampered record can change which backend is believed, but not which object is touched.
pub fn handle_for_backend(session: &str, backend: &str) -> Result<SessionHandle> {
    match backend {
        BACKEND_LOCAL => handle_for_session(session),
        BACKEND_K8S => Ok(SessionHandle {
            session: session.to_string(),
            backend: BACKEND_K8S.to_string(),
            containers: vec![pod_name(session)?],
        }),
        other => bail!(
            "session {session:?} was started by backend {other:?}, which this console cannot \
             stop (it knows only {BACKEND_LOCAL:?} and {BACKEND_K8S:?})"
        ),
    }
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
    /// The authenticated owner, when the console had one. `None` on a record written before
    /// multi-user existed (and on a launcher call that named no owner); the API treats such a
    /// session as "no owner": visible to administrators only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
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

/// Write `<session>/owner` once. An existing owner file is never overwritten.
///
/// The file is metadata, not authority: it lives in the directory the launched agent can write
/// (its own session directory is the one writable mount under `/state`), so authorization uses
/// the launch record instead. It exists because an operator or another tool looking at a
/// session directory should not have to parse the append-only launch record to find out whose
/// session it is.
///
/// A different owner already recorded is an error, not an overwrite: the API rejects a supplied
/// id that another user owns before it gets here, so reaching this is a race or a bug, and
/// silently changing the owner would be worse than a failed launch.
pub fn write_owner_if_absent(state_dir: &Path, owner: &str) -> Result<()> {
    use std::io::Write;
    // The caller validated the name; the file is one line, so a newline cannot forge one.
    if owner.chars().any(char::is_control) {
        bail!("owner {owner:?} contains control characters");
    }
    let path = state_dir.join(OWNER_FILE);
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
    {
        Ok(mut file) => {
            writeln!(file, "{owner}")
                .with_context(|| format!("could not write {}", path.display()))?;
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            let existing = std::fs::read_to_string(&path)
                .with_context(|| format!("could not read {}", path.display()))?;
            let existing = existing.trim();
            if existing == owner {
                Ok(())
            } else {
                bail!(
                    "session directory {} already belongs to {existing:?}, not {owner:?}; the                      owner is never overwritten",
                    state_dir.display()
                )
            }
        }
        Err(error) => Err(error).with_context(|| format!("could not create {}", path.display())),
    }
}

/// The owner recorded in `<session>/owner`, if any. Convenience only; see
/// [`LaunchRecord::owner`] for the authoritative answer.
pub fn read_owner_file(state_dir: &Path) -> Option<String> {
    std::fs::read_to_string(state_dir.join(OWNER_FILE))
        .ok()
        .map(|text| text.trim().to_string())
        .filter(|owner| !owner.is_empty())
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

/// Every session's newest launch record, keyed by session id.
///
/// One pass over the append-only file instead of one `read_launch` per session (which would be
/// quadratic on a long-lived volume): later lines overwrite earlier ones, so the map holds the
/// most recent launch of each session. A missing file is an empty map (a fresh or read-only
/// deployment); a file that cannot be read is an error the caller may treat as "no records".
pub fn read_launches(home: &Path) -> Result<HashMap<String, LaunchRecord>> {
    let path = home.join(LAUNCHES_FILE);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(HashMap::new()),
        Err(error) => {
            return Err(error).with_context(|| format!("could not read {}", path.display()))
        }
    };
    let mut records = HashMap::new();
    for line in text.lines() {
        // A torn append is skipped, not fatal: the earlier record for that session still
        // counts, which is the safe direction for ownership.
        let Ok(record) = serde_json::from_str::<LaunchRecord>(line) else {
            continue;
        };
        records.insert(record.session.clone(), record);
    }
    Ok(records)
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
#[allow(clippy::too_many_arguments)]
fn agent_arguments(
    image: &str,
    session: &str,
    workspace: &Path,
    home: &Path,
    state_dir: &Path,
    human: &Path,
    ephemeral: &Path,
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
    // The workspace is a **seed**, mounted read-only. The session copies it into its own
    // state and works on the copy (`ORBIT_EPHEMERAL`), so `rm -rf` costs the copy and the
    // real tree comes back as a diff. A writable mount here is how the console path used to
    // hand out the one irreversible action the runtime cannot take back.
    args.push("-v".to_string());
    args.push(format!("{}:{WORKDIR_IN_CONTAINER}:ro,z", workspace.display()));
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
    // The workspace copy needs a writable place inside ORBIT_HOME; everything else under
    // `/state` stays read-only, so a session can write its copy but not its own record.
    args.push("-v".to_string());
    args.push(format!(
        "{}:{STATE_ROOT_IN_CONTAINER}/ephemeral/{session}:z",
        ephemeral.display()
    ));
    // The human's side, read-only and outside the session directory: even a model that
    // guesses the path cannot speak in a person's voice.
    args.push("-v".to_string());
    args.push(format!("{}:{HUMAN_ROOT_IN_CONTAINER}:ro,z", human.display()));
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
///
/// `owner` is the authenticated user the session is for. It goes to the **gateway** (never the
/// agent) as `ORBIT_LEDGER_OWNER`, where the ledger writer records it on each usage line. It is
/// not a secret, so a plain `NAME=value` argument is fine; unlike the provider key, which is
/// passed by name only so the value never appears in `ps`.
fn gateway_arguments(image: &str, name: &str, agent: &str, owner: Option<&str>) -> Vec<String> {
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
    if let Some(owner) = owner {
        args.push("-e".to_string());
        args.push(format!("{LEDGER_OWNER_VAR}={owner}"));
    }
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
        // The workspace is a copy; the diff comes back with the session.
        ("ORBIT_EPHEMERAL", "1".to_string()),
        // Where the person's words are, read-only. The host reads this path instead of the
        // session directory, which the model can write.
        ("ORBIT_HUMAN_DIR", HUMAN_ROOT_IN_CONTAINER.to_string()),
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
            Path::new("/srv/home/human/1a2b3c-abcdef"),
            Path::new("/srv/home/ephemeral/1a2b3c-abcdef"),
            &spec,
            "freeorbit-1a2b3c-abcdef",
        );
        assert_eq!(args.first().map(String::as_str), Some("run"));
        assert!(args.contains(&"-d".to_string()));
        assert!(args.contains(&"freeorbit:test".to_string()));
        // The seed is read-only and the copy has its own writable mount: a launcher session
        // cannot destroy the real tree any more than a CLI one can.
        assert!(args.contains(&"/srv/work:/work:ro,z".to_string()));
        assert!(args.contains(&"ORBIT_EPHEMERAL=1".to_string()));
        assert!(args.contains(
            &"/srv/home/ephemeral/1a2b3c-abcdef:/state/ephemeral/1a2b3c-abcdef:z".to_string()
        ));
        // The human's side is read-only and outside the session directory: the model cannot
        // write it even by guessing the path.
        assert!(args.contains(&"/srv/home/human/1a2b3c-abcdef:/human:ro,z".to_string()));
        assert!(args.contains(&"ORBIT_HUMAN_DIR=/human".to_string()));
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
            None,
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
            owner: Some("alice".into()),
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
    fn the_gateway_is_told_who_owns_the_session() {
        let args = gateway_arguments(
            "freeorbit:test",
            "freeorbit-1a2b3c-abcdef-gateway",
            "freeorbit-1a2b3c-abcdef",
            Some("alice"),
        );
        assert!(
            args.contains(&format!("{LEDGER_OWNER_VAR}=alice")),
            "the gateway's ledger needs the owner: {args:?}"
        );
        // The agent never gets it: attribution is the gateway's input.
        let spec = SessionSpec {
            task: "tidy the build".into(),
            owner: Some("alice".into()),
            ..Default::default()
        };
        let agent = agent_arguments(
            "freeorbit:test",
            "1a2b3c-abcdef",
            Path::new("/srv/work"),
            Path::new("/srv/home"),
            Path::new("/srv/home/sessions/1a2b3c-abcdef"),
            Path::new("/srv/home/human/1a2b3c-abcdef"),
            Path::new("/srv/home/ephemeral/1a2b3c-abcdef"),
            &spec,
            "freeorbit-1a2b3c-abcdef",
        );
        assert!(!agent.iter().any(|arg| arg.contains(LEDGER_OWNER_VAR)));

        // No owner, no variable: an unauthenticated launcher call records none.
        let args = gateway_arguments("freeorbit:test", "g", "a", None);
        assert!(!args.iter().any(|arg| arg.contains(LEDGER_OWNER_VAR)));
    }

    #[test]
    fn the_owner_file_is_written_once_and_never_overwritten() {
        let root = std::env::temp_dir().join(format!(
            "orbit-owner-file-{}-{}",
            std::process::id(),
            now_seconds()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        write_owner_if_absent(&root, "alice").unwrap();
        assert_eq!(read_owner_file(&root).as_deref(), Some("alice"));
        assert_eq!(
            std::fs::read_to_string(root.join(OWNER_FILE)).unwrap(),
            "alice\n",
            "one line, so a name cannot forge a second record"
        );
        // A retry by the same owner is a no-op, not an error.
        write_owner_if_absent(&root, "alice").unwrap();
        // A different owner is refused instead of overwriting.
        let error = write_owner_if_absent(&root, "bob").unwrap_err().to_string();
        assert!(error.contains("never overwritten"), "{error}");
        assert_eq!(read_owner_file(&root).as_deref(), Some("alice"));

        // A control character in the name is refused before the file is created.
        let fresh = root.join("fresh");
        std::fs::create_dir_all(&fresh).unwrap();
        assert!(write_owner_if_absent(&fresh, "alice\nmallory").is_err());
        assert!(!fresh.join(OWNER_FILE).exists());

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
