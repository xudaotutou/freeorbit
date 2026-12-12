//! The `/api` surface: a JSON view of the sessions directory, plus the two control actions.
//!
//! Reads go through the shared `orbit-session` crate, so the console and the CLI parse a
//! session the same way. The writes here are small and each has one owner:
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
//! ## Who may see what (P2-4)
//!
//! Every handler that takes a session id resolves **ownership** before it reads anything:
//! the authoritative owner is the owner field of the console's own append-only launch record
//! (`launches.jsonl`, written outside every directory a launched agent can write). The rules:
//!
//! | session | non-administrator | administrator |
//! |---|---|---|
//! | started by the caller | readable, writable | readable, writable |
//! | started by someone else | **404** (as if it did not exist: no existence oracle) | readable, writable |
//! | no owner (started by the CLI or another console) | **404** | readable, writable, `owner: null` |
//!
//! "404, not 403" is deliberate: a 403 would confirm that a session with that id exists and is
//! someone else's. The refusal is byte-for-byte the same answer a nonexistent id gets.
//!
//! ## Quotas and auditing
//!
//! A start is refused with 409 when the owner already has `ORBIT_MAX_SESSIONS_PER_OWNER`
//! active sessions, and with 403 when the gateway's ledger attributes more than
//! `ORBIT_MAX_SPEND_USD_PER_OWNER` to them (see [`crate::quota`] for exactly what that count
//! trusts). Every control action appends one line to `$ORBIT_HOME/console-audit.jsonl`
//! ([`crate::console_audit`]) — the console's own trail, complementary to the gateway's
//! hash-chained usage ledger.
//!
//! Starting a session is behind the [`crate::launcher::Launcher`] seam and is a 501 unless the
//! deployment opted in (`ORBIT_LAUNCHER=local` or `k8s`). Stopping is allowed only for a
//! session this console started, proved by its own append-only launch record; the object
//! names (containers or a Pod) are rebuilt from the validated id and the recorded backend,
//! never read out of that file.

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::rejection::JsonRejection;
use axum::extract::{Extension, Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use orbit_session::{Event, Session};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::auth::Identity;
use crate::config::{LauncherBackend, LAUNCHER_VAR};
use crate::console_audit::{ACTION_LAUNCH, ACTION_MESSAGE, ACTION_STOP};
use crate::ids::validate_session_id;
use crate::launcher::{self, SessionHandle, SessionSpec, NOOP_REFUSAL};
use crate::retention;
use crate::{console_audit, quota, AppState};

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
    /// The authenticated owner recorded in the launch record. `null` for a session started
    /// outside this console (the CLI, a hand-run container): visible to administrators only.
    pub owner: Option<String>,
}

/// `GET /api/sessions` — every session the caller may see, newest first.
///
/// An unreadable sessions root is an empty array, not an error: a fresh install has nothing
/// there yet. An unreadable launch record is treated as "no records", so a non-administrator
/// sees nothing (fail closed) and an administrator sees the sessions with `owner: null`.
pub async fn list_sessions(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<Identity>,
) -> Json<Vec<SessionRow>> {
    let records = launch_records(&state);
    let rows = Session::list(&state.config.home)
        .into_iter()
        .filter_map(|info| {
            let id = info.id().to_string();
            let owner = record_owner(&records, &id);
            if !may_see(&identity, owner.as_deref()) {
                return None;
            }
            Some(SessionRow {
                session: id,
                status: info.meta.status.clone(),
                turns: info.meta.turns,
                cost_usd: info.meta.cost_usd,
                task: info.meta.task.clone(),
                owner,
            })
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
    /// True while the host holds the session's `.lock` (the same signal `orbitd watch` uses).
    pub running: bool,
    /// The authenticated owner from the launch record; `null` when there is none.
    pub owner: Option<String>,
    /// Which agent loop (harness) ran the session; `null` for records written before the
    /// harness set existed.
    pub harness: Option<String>,
    /// The digest of the component bytes that ran, as the host recorded them. Recorded, not
    /// pinned: the API shows what ran, it does not vouch for it.
    pub component_sha256: Option<String>,
    /// The background tasks the session started, including which loop approached each
    /// delegated subtask. `shell` tasks carry `harness: null`.
    pub subtasks: Vec<TaskView>,
}

/// One task as the session's append-only ledger records it.
#[derive(Debug, serde::Serialize)]
pub struct TaskView {
    pub id: u32,
    pub kind: String,
    pub harness: Option<String>,
    pub at: String,
    pub state: String,
    pub output: Option<String>,
}

/// `GET /api/sessions/{id}`.
pub async fn session_detail(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Extension(identity): Extension<Identity>,
) -> Result<Json<SessionDetail>, ApiError> {
    let (session, _dir, owner) = open_session_for(&state, &identity, &id)?;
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
        owner,
        harness: meta.harness,
        component_sha256: meta.component_sha256,
        subtasks: session
            .tasks()
            .into_iter()
            .map(|task| TaskView {
                id: task.id,
                kind: task.kind,
                harness: task.harness,
                at: task.at,
                state: task.state,
                output: task.output,
            })
            .collect(),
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
/// 400 and starts nothing. The 409 and 403 quota refusals are documented in the module docs.
///
/// The authenticated caller becomes the session's owner: it is recorded in `launches.jsonl`
/// (authoritative), in `<session>/owner` (convenience), and passed to the gateway as
/// `ORBIT_LEDGER_OWNER` so the spending ledger can attribute the session's cost.
pub async fn create_session(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<Identity>,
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

    // 1. Quotas. Both read what the console can honestly count, and both fail closed: an
    //    active session the runtime cannot describe counts against the session quota, and a
    //    ledger the console cannot read is an error rather than "no spend".
    enforce_session_quota(&state, &identity.user).await?;
    enforce_spend_quota(&state, &identity.user)?;

    // 2. An explicitly named id must be genuinely new. The installer of a record is never
    //    adopted: that would hand a caller someone else's (or the CLI's) session directory.
    if let Some(session) = body.session.as_deref() {
        reject_existing_session(&state, &identity, session)?;
    }

    // Kept for the audit row: a failed start still has the id the caller named, if any.
    let requested_session = body.session.clone();
    let spec = SessionSpec {
        task: body.task,
        session: body.session,
        workspace: None,
        model: body.model,
        max_cost_usd: None,
        owner: Some(identity.user.clone()),
    };
    let handle = match state.launcher.start(spec).await {
        Ok(handle) => handle,
        Err(error) => {
            // A failed start wrote no session record (the launcher cleans up half a start), so
            // the row records the attempted id when the caller supplied one, and is skipped
            // otherwise: without a session id the row could not identify anything.
            if let Some(session) = requested_session.as_deref() {
                console_audit::record(
                    &state.config.home,
                    &identity.user,
                    ACTION_LAUNCH,
                    session,
                    false,
                );
            }
            return Err(ApiError::internal(format!(
                "could not start the session: {error:#}"
            )));
        }
    };
    console_audit::record(
        &state.config.home,
        &identity.user,
        ACTION_LAUNCH,
        &handle.session,
        true,
    );
    Ok((StatusCode::CREATED, Json(handle)))
}

/// `DELETE /api/sessions/{id}` — stop a session this console started.
///
/// "Started by this console" is answered by the console's own append-only launch record, not
/// by anything in a session directory (a model can write those). A session started elsewhere
/// (by hand with `container/run.sh`, or by another console) is a 409 for an administrator and
/// invisible (404) to everyone else. The containers removed are rebuilt from the validated id,
/// so a tampered record cannot point the stop at someone else's containers.
pub async fn delete_session(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Extension(identity): Extension<Identity>,
) -> Result<Json<Value>, ApiError> {
    if state.config.launcher.backend == LauncherBackend::None {
        return Err(ApiError::not_implemented(no_launcher_message()));
    }
    // Ownership is checked without opening the session directory: a Kubernetes session's
    // record lives in its Pod, so there may be no local directory to open.
    ensure_visible(&state, &identity, &id)?;

    let Some(record) = launcher::read_launch(&state.config.home, &id).map_err(|error| {
        ApiError::internal(format!("could not read the launch record: {error:#}"))
    })?
    else {
        // An id with no directory is a 404, a directory with no record is a 409. Neither ever
        // runs a runtime command.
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
    let outcome = state.launcher.stop(&handle).await;
    console_audit::record(
        &state.config.home,
        &identity.user,
        ACTION_STOP,
        &id,
        outcome.is_ok(),
    );
    outcome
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

// --- ownership ---------------------------------------------------------------------------

/// Every session's newest launch record. Unreadable is "no records", the fail-closed answer.
fn launch_records(state: &AppState) -> HashMap<String, launcher::LaunchRecord> {
    match launcher::read_launches(&state.config.home) {
        Ok(records) => records,
        Err(error) => {
            eprintln!(
                "orbitd-console: warning: could not read the launch record ({}); treating every \
                 session as unowned: {error:#}",
                state.config.home.join(launcher::LAUNCHES_FILE).display()
            );
            HashMap::new()
        }
    }
}

/// The owner recorded for a session, or `None` when this console never started it.
fn record_owner(
    records: &HashMap<String, launcher::LaunchRecord>,
    session: &str,
) -> Option<String> {
    records.get(session).and_then(|record| record.owner.clone())
}

/// The backend that launched a session, from the console's own record.
///
/// It decides where the human channel lives: a `local` session's inbox is a directory on this
/// host (the console writes it, the container reads it read-only), while a `k8s` session's is
/// inside its Pod and unreachable from here.
fn record_backend(
    records: &HashMap<String, launcher::LaunchRecord>,
    session: &str,
) -> Option<String> {
    records.get(session).map(|record| record.backend.clone())
}

/// Whether `identity` may see a session with this owner.
///
/// Administrators see everything; everyone else sees exactly the sessions they own. A session
/// with no owner (the CLI, another console, a record written before multi-user) is
/// administrator-only: there is no person to attribute it to.
fn may_see(identity: &Identity, owner: Option<&str>) -> bool {
    if identity.admin {
        return true;
    }
    matches!(owner, Some(owner) if owner == identity.user)
}

/// Resolve a URL id to a session **the caller may see**, validating the id before any
/// filesystem call and refusing an invisible session exactly as a nonexistent one.
///
/// Returns the opened session, its directory and its owner (`None` for administrator-only
/// sessions with no launch record).
fn open_session_for(
    state: &AppState,
    identity: &Identity,
    id: &str,
) -> Result<(Session, std::path::PathBuf, Option<String>), ApiError> {
    let owner = ensure_visible(state, identity, id)?;
    let (session, dir) = open_session(state, id)?;
    Ok((session, dir, owner))
}

/// Check that the caller may see this session **without reading it**, and return its owner.
///
/// This is what `DELETE` needs: a Kubernetes session's record lives in its Pod, so there is
/// no local session directory to open, but ownership still decides whether the caller may
/// stop it. Malformed ids stay a 400 (they are not a session and the message names the rule);
/// an invisible session gets byte-for-byte the answer a nonexistent id gets, because a 403
/// would confirm that a session with that id exists and belongs to someone else.
fn ensure_visible(
    state: &AppState,
    identity: &Identity,
    id: &str,
) -> Result<Option<String>, ApiError> {
    validate_session_id(id).map_err(|error| ApiError::bad_request(error.to_string()))?;
    let records = launch_records(state);
    let owner = record_owner(&records, id);
    if !may_see(identity, owner.as_deref()) {
        return Err(ApiError::not_found(format!("no session with id {id:?}")));
    }
    Ok(owner)
}

/// Resolve the URL id to an open session, validating it before any filesystem call.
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

/// Refuse a supplied session id that already names a session.
///
/// A record this console wrote is a conflict (409) for its owner and invisible (404) to
/// everyone else. An existing session directory with a `meta.json` (the CLI's) or with an
/// owner file is a conflict too: adopting it would let a caller take over a session they did
/// not start. A directory left behind by a failed launch has neither, so a retry with the id
/// the UI was shown keeps working.
fn reject_existing_session(
    state: &AppState,
    identity: &Identity,
    session: &str,
) -> Result<(), ApiError> {
    let records = launch_records(state);
    if records.contains_key(session) {
        let owner = record_owner(&records, session);
        if !may_see(identity, owner.as_deref()) {
            return Err(ApiError::not_found(format!(
                "no session with id {session:?}"
            )));
        }
        return Err(ApiError::conflict(format!(
            "session {session:?} already exists; a session record is never reused. Choose \
             another id, or omit \"session\" and let the console generate one."
        )));
    }
    let state_dir = state.config.home.join("sessions").join(session);
    if state_dir.join("meta.json").is_file() {
        return Err(ApiError::conflict(format!(
            "a session record with id {session:?} already exists; a session record is never \
             reused. Choose another id, or omit \"session\" and let the console generate one."
        )));
    }
    if let Some(owner) = launcher::read_owner_file(&state_dir) {
        if owner != identity.user && !identity.admin {
            return Err(ApiError::not_found(format!(
                "no session with id {session:?}"
            )));
        }
        return Err(ApiError::conflict(format!(
            "session {session:?} already belongs to {owner:?}; a session record is never reused"
        )));
    }
    Ok(())
}

// --- quotas ------------------------------------------------------------------------------

/// Refuse a start when the owner already has the configured number of active sessions.
///
/// "Active" is what the launcher's backend can honestly report: a session whose launch record
/// exists and whose containers/Pod are still running. A state the backend cannot answer
/// ([`launcher::SessionStatus::Unknown`]) counts as active, so a broken runtime cannot be used
/// to bypass the quota; a session that has exited does not count, because it no longer
/// consumes a slot.
async fn enforce_session_quota(state: &AppState, owner: &str) -> Result<(), ApiError> {
    let limit = state.config.max_sessions_per_owner;
    if limit == 0 {
        return Ok(());
    }
    let active = active_sessions(state, owner).await?;
    if active as u64 >= limit {
        return Err(ApiError::conflict(format!(
            "session quota reached for {owner:?}: {active} active session(s), limit {limit} \
             (ORBIT_MAX_SESSIONS_PER_OWNER). Stop or delete one, or set \
             ORBIT_MAX_SESSIONS_PER_OWNER=0 for no limit."
        )));
    }
    Ok(())
}

/// The number of the owner's sessions the backend still reports as running (or cannot say).
async fn active_sessions(state: &AppState, owner: &str) -> Result<usize, ApiError> {
    let records = launcher::read_launches(&state.config.home).map_err(|error| {
        ApiError::internal(format!(
            "could not read the launch record to count active sessions: {error:#}"
        ))
    })?;
    let mut active = 0usize;
    for record in records
        .values()
        .filter(|record| record.owner.as_deref() == Some(owner))
    {
        let handle = match launcher::handle_for_backend(&record.session, &record.backend) {
            Ok(handle) => handle,
            Err(_) => {
                // A record this console cannot turn into a handle still marks a session that
                // may be running: count it rather than let it slip past the quota.
                active += 1;
                continue;
            }
        };
        match state.launcher.status(&handle).await {
            Ok(launcher::SessionStatus::Exited { .. }) => {}
            // Running, or an answer the backend cannot give: fail closed.
            Ok(launcher::SessionStatus::Running) | Ok(launcher::SessionStatus::Unknown) => {
                active += 1
            }
            Err(_) => active += 1,
        }
    }
    Ok(active)
}

/// Refuse a start when the gateway's ledger attributes too much spend to the owner.
///
/// The ledger is the gateway's evidence (`docs/audit.md`); the console only sums the lines
/// that name this owner. A ledger without owner attribution reads 0 and enforces nothing —
/// [`crate::quota`] documents why, and the 403 reports the number it used so an operator can
/// see whether the attribution is real.
fn enforce_spend_quota(state: &AppState, owner: &str) -> Result<(), ApiError> {
    let limit = state.config.max_spend_usd_per_owner;
    if limit <= 0.0 {
        return Ok(());
    }
    let spent = quota::spend_usd_for_owner(&state.config.audit_file, owner).map_err(|error| {
        ApiError::internal(format!(
            "could not read the usage ledger {} to check the spend quota: {error}",
            state.config.audit_file.display()
        ))
    })?;
    if spent > limit {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            format!(
                "spend quota reached for {owner:?}: ${spent:.2} attributed in {} against a \
                 limit of ${limit:.2} (ORBIT_MAX_SPEND_USD_PER_OWNER). Lines without an owner \
                 field are not counted; set ORBIT_MAX_SPEND_USD_PER_OWNER=0 for no limit.",
                state.config.audit_file.display()
            ),
        ));
    }
    Ok(())
}

// --- retention ---------------------------------------------------------------------------

/// `GET /api/retention` — what the next sweep would remove (administrators only).
pub async fn retention_report(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<Identity>,
) -> Result<Json<Value>, ApiError> {
    require_admin(&identity)?;
    let days = state.config.retention_days;
    let now = retention::now_seconds();
    let candidates = retention::candidates(&state.config.home, days, now);
    Ok(Json(json!({
        "days": days,
        "enabled": days > 0,
        "cutoff": retention::cutoff_for(days, now),
        "root": state.config.home.join(retention::EPHEMERAL_DIR).display().to_string(),
        "candidates": candidates,
    })))
}

/// `POST /api/retention/prune` — run the sweep now (administrators only).
///
/// The sweep only removes disposable `ephemeral/<session>` entries; `sessions/` is not in
/// scope. With `ORBIT_RETENTION_DAYS=0` it removes nothing and says so.
pub async fn retention_prune(
    State(state): State<Arc<AppState>>,
    Extension(identity): Extension<Identity>,
) -> Result<Json<Value>, ApiError> {
    require_admin(&identity)?;
    let report = retention::prune(
        &state.config.home,
        state.config.retention_days,
        retention::now_seconds(),
    );
    retention::log_report(&report);
    Ok(Json(serde_json::to_value(report).map_err(|error| {
        ApiError::internal(format!("could not serialize the retention report: {error}"))
    })?))
}

/// The administrator gate for the retention endpoints: 403, not a hidden 404. The caller is
/// authenticated already; "you may not" is the honest answer.
fn require_admin(identity: &Identity) -> Result<(), ApiError> {
    if identity.admin {
        return Ok(());
    }
    Err(ApiError::new(
        StatusCode::FORBIDDEN,
        format!(
            "this endpoint is for administrators only; {:?} is not one in this deployment",
            identity.user
        ),
    ))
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
    Extension(identity): Extension<Identity>,
    Query(params): Query<HashMap<String, String>>,
) -> Result<Json<Vec<EventRow>>, ApiError> {
    let since = match params.get("since") {
        None => None,
        Some(raw) => Some(raw.parse::<usize>().map_err(|_| {
            ApiError::bad_request(format!("since must be a non-negative integer, got {raw:?}"))
        })?),
    };
    let (session, _dir, _owner) = open_session_for(&state, &identity, &id)?;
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
    Extension(identity): Extension<Identity>,
    body: Result<Json<SendMessageBody>, JsonRejection>,
) -> Result<Json<Value>, ApiError> {
    let Json(body) = body.map_err(|rejection| {
        ApiError::bad_request(format!(
            "body must be a JSON object with a \"text\" string ({})",
            rejection.body_text()
        ))
    })?;
    validate_message(&body.text)?;
    ensure_visible(&state, &identity, &id)?;

    let records = launch_records(&state);
    let backend = record_backend(&records, &id);
    if backend.as_deref() == Some("k8s") {
        // The Pod's human channel is a volume only the Pod sees. Writing a file on this host
        // would look like it worked and reach nobody, so refuse and say where the door is.
        return Err(ApiError::not_implemented(format!(
            "session {id:?} runs as a Kubernetes Pod: its human channel is inside the Pod and              is not reachable from the console. Mount a claim the console and the Pod share              (ORBIT_LAUNCHER_HUMAN_PVC) — until then this session can be stopped, not talked to."
        )));
    }

    // A session started by hand must exist on disk; a launched one is proved by its record.
    // Without this check a message to a nonexistent id would create a directory and answer 200.
    if backend.is_none() {
        open_session_for(&state, &identity, &id)?;
    }
    // One resolution for every door: the console and `orbitd say` both write where the host
    // reads. It used to be decided here (launched vs by hand), and the terminal wrote
    // somewhere else, so a person's message to a launched session vanished while the terminal
    // said it had been sent.
    let outcome = orbit_session::send_human(&state.config.home, &id, &body.text);
    console_audit::record(
        &state.config.home,
        &identity.user,
        ACTION_MESSAGE,
        &id,
        outcome.is_ok(),
    );
    outcome.map_err(|error| {
        ApiError::internal(format!("could not write the human inbox: {error:#}"))
    })?;
    Ok(Json(json!({ "ok": true })))
}

/// `POST /api/sessions/{id}/stop` — touch the `stop` file the running host watches.
///
/// It asks the host to stop the command that is running now; it does not kill a session,
/// stop a container or decide that a run is over. The host removes the file when it acts.
pub async fn request_stop(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Extension(identity): Extension<Identity>,
) -> Result<Json<Value>, ApiError> {
    ensure_visible(&state, &identity, &id)?;
    let records = launch_records(&state);
    if record_backend(&records, &id).as_deref() == Some("k8s") {
        // The host reads `stop` from its own session directory; a Pod's is its own volume, so
        // touching one here would be a no-op that reported success.
        return Err(ApiError::not_implemented(format!(
            "session {id:?} runs as a Kubernetes Pod: its stop file is inside the Pod. Use              DELETE /api/sessions/{id} to stop the session itself."
        )));
    }
    let (session, _dir, _owner) = open_session_for(&state, &identity, &id)?;
    let outcome = session.request_stop();
    console_audit::record(
        &state.config.home,
        &identity.user,
        ACTION_STOP,
        &id,
        outcome.is_ok(),
    );
    outcome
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

    /// The request is well-formed but conflicts with this console's own state: a quota, or a
    /// stop of a session the console never started, or an existing session id.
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
