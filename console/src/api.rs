//! The `/api` surface: a read-mostly JSON view of the sessions directory.
//!
//! Reads go through the shared `orbit-session` crate, so the console, the TUI and the CLI
//! parse a session the same way. There are exactly **two writes** in this file, and both
//! are the session crate's own — [`Session::send_human`] (append one line to
//! `human/inbox.jsonl`) and [`Session::request_stop`] (touch `stop`). Nothing here writes
//! `meta.json` or `transcript.json`; those are the runtime's and the model's surfaces
//! respectively (ADR 0006).
//!
//! Everything read here is untrusted content: `meta.json` is model-influenced and the
//! transcript is the model's working memory. The console shows it and never decides
//! anything from it — status comes from the host's lock, spend is the gateway's ledger.
//! That is why the `/sessions` list reports what the files claim and the README says so.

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

use crate::ids::validate_session_id;
use crate::AppState;

/// One human message line. The inbox is line-oriented, so this is deliberately short.
pub const MAX_MESSAGE_BYTES: usize = 64 * 1024;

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
