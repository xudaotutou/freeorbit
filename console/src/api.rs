//! The `/api` surface: a JSON view of the sessions directory, plus the two control actions.
//!
//! Reads go through the shared `orbit-session` crate, so the console, the TUI and the CLI
//! parse a session the same way. The writes here are small and each has one owner:
//! [`Session::send_human`] (append one line to `human/inbox.jsonl`), [`Session::request_stop`]
//! (touch `stop`), and — when a launcher is configured — [`crate::launcher::Launcher::start`]
//! / [`crate::launcher::Launcher::stop`], which write the console's own
//! `$ORBIT_HOME/launches.jsonl` record. Nothing here writes `meta.json` or `transcript.json`;
//! those are the runtime's and the model's surfaces respectively (ADR 0006).
//!
//! Everything read here is untrusted content: `meta.json` is model-influenced and the
//! transcript is the model's working memory. The console shows it and never decides
//! anything from it — status comes from the host's lock, spend is the gateway's ledger.
//! That is why the `/sessions` list reports what the files claim and the README says so.
//!
//! Starting a session is behind the [`crate::launcher::Launcher`] seam and is a 501 unless the
//! deployment opted in (`ORBIT_LAUNCHER=local` or `k8s`). Stopping is allowed only for a
//! session this console started, proved by its own append-only launch record; the object
//! names (containers or a Pod) are rebuilt from the validated id and the recorded backend,
//! never read out of that file.

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use orbit_session::{Event, Session};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::config::{LauncherBackend, LAUNCHER_VAR};
use crate::ids::validate_session_id;
use crate::launcher::{self, SessionHandle, SessionSpec, NOOP_REFUSAL};
use crate::AppState;

/// One human message line. The inbox is line-oriented, so this is deliberately short.
pub const MAX_MESSAGE_BYTES: usize = 64 * 1024;

/// The longest task prompt the start endpoint accepts, in bytes.
pub const MAX_TASK_BYTES: usize = 64 * 1024;

/// The longest model name the start endpoint accepts, in bytes.
pub const MAX_MODEL_BYTES: usize = 512;

/// `GET /api/health` — the only unauthenticated route, and it says nothing but "up".
pub async fn health() -> Json<Value> {
    Json(json!({ "ok": true }))
}

/// One row of `GET /api/sessions`.
#[derive(Debug, Serialize)]
pub struct SessionRow {
    pub session: String,
    pub status: String,
    pub turns: u64,
    pub cost_usd: f64,
    pub task: String,
}

/// `GET /api/sessions` — every session directory, newest first, as `Session::list` orders it.
///
/// An unreadable sessions root is an empty array, not an error: a fresh install has nothing
/// there yet.
pub async fn list_sessions(State(state): State<Arc<AppState>>) -> Json<Vec<SessionRow>> {
    let rows = Session::list(&state.config.home)
        .into_iter()
        .map(|info| SessionRow {
            session: info.id().to_string(),
            status: info.meta.status.clone(),
            turns: info.meta.turns,
            cost_usd: info.meta.cost_usd,
            task: info.meta.task.clone(),
        })
        .collect();
    Json(rows)
}

/// `GET /api/sessions/{id}` — `meta.json` plus the summary the model wrote, and whether the
/// host's lock is held right now.
#[derive(Debug, Serialize)]
pub struct SessionDetail {
    pub session: String,
    pub task: String,
    pub status: String,
    pub turns: u64,
    pub in_tokens: u64,
    pub out_tokens: u64,
    pub cached_tokens: u64,
    pub cost_usd: f64,
    pub started: String,
    pub finished: Option<String>,
    pub summary: Option<String>,
    /// True while the host holds the session's `.lock` (the same signal the TUI uses).
    pub running: bool,
}

/// `GET /api/sessions/{id}`.
pub async fn session_detail(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<SessionDetail>, ApiError> {
    let (session, _dir) = open_session(&state, &id)?;
    let meta = session.meta();
    Ok(Json(SessionDetail {
        // The directory name is what the URL addressed; `meta.session` should agree, but a
        // half-written or older meta.json must not silently change the answer's identity.
        session: session.id(),
        task: meta.task,
        status: meta.status,
        turns: meta.turns,
        in_tokens: meta.in_tokens,
        out_tokens: meta.out_tokens,
        cached_tokens: meta.cached_tokens,
        cost_usd: meta.cost_usd,
        started: meta.started,
        finished: meta.finished,
        summary: meta.summary,
        running: session.is_running(),
    }))
}

/// The body of `POST /api/sessions`.
///
/// Deliberately three fields: the task, an optional id (so a UI can retry idempotently with
/// the id it was shown) and an optional model. The workspace is not caller-controlled — a
/// browser naming a host path would be a mount of the operator's filesystem into a container
/// the model can write, so the launcher chooses `<home>/workspaces/<session>`.
#[derive(Debug, Deserialize)]
pub struct CreateSessionBody {
    pub task: String,
    #[serde(default)]
    pub session: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
}

/// `POST /api/sessions` — start a session through the configured launcher.
///
/// 201 with the [`SessionHandle`] when the backend accepted it. 501 when the deployment has
/// no launcher (`ORBIT_LAUNCHER=none`, the default): a read-only console says so instead of
/// pretending. A launcher failure is a 500 with the runtime's reason; a bad task or id is a
/// 400 and starts nothing.
pub async fn create_session(
    State(state): State<Arc<AppState>>,
    body: Result<Json<CreateSessionBody>, JsonRejection>,
) -> Result<(StatusCode, Json<SessionHandle>), ApiError> {
    if state.config.launcher.backend == LauncherBackend::None {
        return Err(ApiError::not_implemented(no_launcher_message()));
    }
    let Json(body) = body.map_err(|rejection| {
        ApiError::bad_request(format!(
            "body must be a JSON object with a \"task\" string and optional \"session\" and \
             \"model\" strings ({})",
            rejection.body_text()
        ))
    })?;
    validate_task(&body.task)?;
    if let Some(session) = body.session.as_deref() {
        validate_session_id(session).map_err(|error| {
            ApiError::bad_request(format!("session id {session:?} is invalid: {error}"))
        })?;
    }
    if let Some(model) = body.model.as_deref() {
        validate_model(model)?;
    }

    let spec = SessionSpec {
        task: body.task,
        session: body.session,
        workspace: None,
        model: body.model,
        max_cost_usd: None,
    };
    let handle =
        state.launcher.start(spec).await.map_err(|error| {
            ApiError::internal(format!("could not start the session: {error:#}"))
        })?;
    Ok((StatusCode::CREATED, Json(handle)))
}

/// `DELETE /api/sessions/{id}` — stop a session this console started.
///
/// "Started by this console" is answered by the console's own append-only launch record, not
/// by anything in a session directory (a model can write those). A session started elsewhere
/// (by hand with `container/run.sh`, or by another console) is a 409: the console has no
/// handle it can honestly stop. The containers removed are rebuilt from the validated id, so
/// a tampered record cannot point the stop at someone else's containers.
pub async fn delete_session(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    if state.config.launcher.backend == LauncherBackend::None {
        return Err(ApiError::not_implemented(no_launcher_message()));
    }
    validate_session_id(&id)
        .map_err(|error| ApiError::bad_request(format!("session id {id:?} is invalid: {error}")))?;

    let Some(record) = launcher::read_launch(&state.config.home, &id).map_err(|error| {
        ApiError::internal(format!("could not read the launch record: {error:#}"))
    })?
    else {
        // Distinguish "no such session" from "someone else's session": an id with no
        // directory is a 404, a directory with no record is a 409. Neither ever runs a
        // runtime command.
        if !state.config.home.join("sessions").join(&id).is_dir() {
            return Err(ApiError::not_found(format!("no session with id {id:?}")));
        }
        return Err(ApiError::conflict(format!(
            "session {id:?} was not started by this console, so it cannot be stopped here: \
             only sessions with a launch record in {} are ours to remove",
            state.config.home.join(launcher::LAUNCHES_FILE).display()
        )));
    };

    // Rebuild the handle for the backend that recorded the launch: a Kubernetes session's
    // object is a Pod, a local session's is a container pair. The names come from the id.
    let handle = launcher::handle_for_backend(&id, &record.backend)
        .map_err(|error| ApiError::bad_request(format!("could not build a handle: {error:#}")))?;
    state
        .launcher
        .stop(&handle)
        .await
        .map_err(|error| ApiError::internal(format!("could not stop session {id:?}: {error:#}")))?;
    Ok(Json(json!({
        "ok": true,
        "session": id,
        "backend": record.backend,
        "stopped": handle.containers,
    })))
}

/// One shape for "this deployment cannot start sessions".
fn no_launcher_message() -> String {
    format!(
        "{NOOP_REFUSAL}: {LAUNCHER_VAR}=none is the read-only default. Restart the console \
         with ORBIT_LAUNCHER=local (and a container runtime it may call) or \
         ORBIT_LAUNCHER=k8s (and a kubectl it may call) to enable starting sessions. \
         Everything else on this API keeps working."
    )
}

/// A task must be a real prompt: non-blank and bounded.
fn validate_task(task: &str) -> Result<(), ApiError> {
    if task.trim().is_empty() {
        return Err(ApiError::bad_request("task must not be empty"));
    }
    if task.len() > MAX_TASK_BYTES {
        return Err(ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            format!("task must be at most {MAX_TASK_BYTES} bytes"),
        ));
    }
    Ok(())
}

/// A model name must be a plain token, not something the runtime could interpret oddly.
fn validate_model(model: &str) -> Result<(), ApiError> {
    if model.trim().is_empty() {
        return Err(ApiError::bad_request(
            "model must not be blank when present",
        ));
    }
    if model.len() > MAX_MODEL_BYTES {
        return Err(ApiError::bad_request(format!(
            "model must be at most {MAX_MODEL_BYTES} bytes"
        )));
    }
    if model.chars().any(char::is_control) {
        return Err(ApiError::bad_request(
            "model must not contain control characters",
        ));
    }
    Ok(())
}

/// One timeline row as the API returns it. `kind` is the session crate's vocabulary
/// (`system`, `model`, `tool`, `human`, `status`, `task`, `done`, `unknown`).
#[derive(Debug, Serialize)]
pub struct EventRow {
    pub seq: usize,
    pub kind: &'static str,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
}

impl From<Event> for EventRow {
    fn from(event: Event) -> Self {
        Self {
            seq: event.seq,
            kind: event.kind.as_str(),
            detail: event.detail,
            at: event.at,
        }
    }
}

/// `GET /api/sessions/{id}/events?since=N` — the timeline, paged by absolute `seq`.
///
/// Read-only. `since` is the last seq the caller has seen; a missing or empty `since` means
/// "from the beginning", and a malformed one is a 400 rather than a silent full re-read.
pub async fn session_events(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Result<Json<Vec<EventRow>>, ApiError> {
    let since = match params.get("since") {
        None => None,
        Some(raw) => Some(raw.parse::<usize>().map_err(|_| {
            ApiError::bad_request(format!("since must be a non-negative integer, got {raw:?}"))
        })?),
    };
    let (session, _dir) = open_session(&state, &id)?;
    Ok(Json(
        session
            .timeline(since)
            .into_iter()
            .map(EventRow::from)
            .collect(),
    ))
}

/// The body of `POST /api/sessions/{id}/messages`.
#[derive(Debug, Deserialize)]
pub struct SendMessageBody {
    pub text: String,
}

/// `POST /api/sessions/{id}/messages` — append one line to the human's inbox.
///
/// This is the console → agent direction, which is trusted input by design: the agent may
/// only read `human/inbox.jsonl`, never write it (ADR 0006, P0-2). The transcript is not
/// touched: it belongs to the model.
pub async fn send_message(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    body: Result<Json<SendMessageBody>, JsonRejection>,
) -> Result<Json<Value>, ApiError> {
    let Json(body) = body.map_err(|rejection| {
        ApiError::bad_request(format!(
            "body must be a JSON object with a \"text\" string ({})",
            rejection.body_text()
        ))
    })?;
    validate_message(&body.text)?;
    let (session, _dir) = open_session(&state, &id)?;
    session
        .send_human(&body.text)
        .map_err(|error| ApiError::internal(format!("could not write the human inbox: {error}")))?;
    Ok(Json(json!({ "ok": true })))
}

/// `POST /api/sessions/{id}/stop` — touch the `stop` file the running host watches.
///
/// It asks the host to stop the command that is running now; it does not kill a session,
/// stop a container or decide that a run is over. The host removes the file when it acts.
pub async fn request_stop(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let (session, _dir) = open_session(&state, &id)?;
    session
        .request_stop()
        .map_err(|error| ApiError::internal(format!("could not touch the stop file: {error}")))?;
    Ok(Json(json!({ "ok": true })))
}

/// The one shape every API error has, so the UI can show `error` without guessing.
#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    message: String,
}

impl ApiError {
    pub fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }

    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, message)
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, message)
    }

    /// The request is well-formed but conflicts with this console's own state: stopping a
    /// session the console never started.
    pub fn conflict(message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, message)
    }

    /// The deployment does not offer this operation (no launcher configured).
    pub fn not_implemented(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_IMPLEMENTED, message)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, message)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status, Json(json!({ "error": self.message }))).into_response()
    }
}

/// Validate a human message before it touches the filesystem.
///
/// The inbox is one message per line: embedded newlines would turn one request into several
/// messages and let a caller forge a transcript-shaped `[human] ...` sequence of lines. One
/// line per request keeps the write surface exactly as small as it claims to be.
fn validate_message(text: &str) -> Result<(), ApiError> {
    if text.trim().is_empty() {
        return Err(ApiError::bad_request("text must not be empty"));
    }
    if text.contains(['\n', '\r']) {
        return Err(ApiError::bad_request(
            "text must be one line: the inbox is one message per line, so newlines are refused",
        ));
    }
    if text.len() > MAX_MESSAGE_BYTES {
        return Err(ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            format!("text must be at most {MAX_MESSAGE_BYTES} bytes"),
        ));
    }
    Ok(())
}

/// Resolve a URL id to an open session, validating it before any filesystem call.
///
/// The id rules are [`validate_session_id`]'s. As defense in depth the resolved directory is
/// canonicalized and must still live under `<home>/sessions`, so a symlinked session
/// directory cannot turn an id into a read outside the sessions root.
fn open_session(state: &AppState, id: &str) -> Result<(Session, std::path::PathBuf), ApiError> {
    validate_session_id(id).map_err(|error| ApiError::bad_request(error.to_string()))?;

    let sessions_root = state.config.home.join("sessions");
    let dir = sessions_root.join(id);
    if !sessions_root.is_dir() {
        return Err(ApiError::not_found(format!("no session with id {id:?}")));
    }
    if !dir.is_dir() {
        return Err(ApiError::not_found(format!("no session with id {id:?}")));
    }
    let resolved_root = sessions_root.canonicalize().map_err(|error| {
        ApiError::internal(format!("could not read the sessions root: {error}"))
    })?;
    let resolved_dir = dir
        .canonicalize()
        .map_err(|error| ApiError::not_found(format!("no session with id {id:?}: {error}")))?;
    if !resolved_dir.starts_with(&resolved_root) {
        return Err(ApiError::bad_request(format!(
            "session id {id:?} resolves outside the sessions root"
        )));
    }
    let session = Session::open(&dir)
        .map_err(|error| ApiError::internal(format!("could not open session {id:?}: {error}")))?;
    Ok((session, dir))
}
