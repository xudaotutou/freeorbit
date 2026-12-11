//! FreeOrbit console: the control plane outside the runtime (ADR 0006).
//!
//! This crate is the HTTP half of the browser console. It is deliberately small and
//! deliberately boring:
//!
//! - **No provider credential of its own.** The console never uses a key for a model call and
//!   has no code path that could. One exception is deliberate and confined to
//!   [`launcher`]: an opted-in `LocalLauncher` reads the key file at launch time to hand the
//!   value to a session's **gateway** container — never to the agent, and never on a command
//!   line. A source-hygiene test in `tests/security.rs` fails if any other module names a
//!   provider credential.
//! - **No authority derived from what the model writes.** `meta.json` and the transcript are
//!   untrusted content; the console displays them. Liveness is the host's lock, and spend is
//!   the gateway's ledger — not fields this service is allowed to trust.
//! - **Read-mostly, with two narrow writes.** The session crate's append to
//!   `human/inbox.jsonl` and its `stop` touch are the only writes to a session directory. The
//!   console also appends its own launch record (`$ORBIT_HOME/launches.jsonl`), because "who
//!   started this session" must not be answerable from a model-writable file (ADR 0006), and
//!   its own action audit (`$ORBIT_HOME/console-audit.jsonl`). Neither is under a path a
//!   launched agent can write.
//! - **Starting a session is a deliberate, pluggable operation.** A read-only deployment gets
//!   [`launcher::NoopLauncher`] and answers 501 to a start; a deployment that opted in gets
//!   [`launcher::LocalLauncher`] (one agent container and one gateway container per session
//!   through the operator's container runtime) or [`launcher::K8sLauncher`] (one Pod per
//!   session through the operator's `kubectl`). The API names no runtime. The gateway's
//!   provider key reaches the gateway container only — an environment variable or a Secret
//!   reference for Kubernetes, the runtime's own environment for podman — and the agent
//!   container never receives it.
//!
//! Layout:
//!
//! | module | what it owns |
//! |---|---|
//! | [`config`] | environment parsing, the fail-closed auth/launcher rules and the quotas |
//! | [`auth`] | identity middleware (`token` / `header` / `jwt`) for every route but `/api/health` |
//! | [`jwt`] | HS256 verification: base64url + HMAC-SHA256, `exp`/`nbf`/`iss`/`aud` |
//! | [`ids`] | session id validation (one path component, never escapes the root) |
//! | [`api`] | the `/api` handlers, ownership, quotas, and their JSON |
//! | [`launcher`] | the `Launcher` seam: start/status/stop a session, the launch record, owner |
//! | [`console_audit`] | the console's own append-only action audit |
//! | [`quota`] | reading the gateway's ledger for the per-owner spend quota |
//! | [`retention`] | pruning disposable `ephemeral/` workspace copies, never session records |
//! | [`assets`] | static files from `ui/dist`, with a traversal-proof resolver |
//!
//! The binary is [`main`](../src/main.rs): parse config, bind, print the address, serve.
//! Tests drive the same router over a real TCP socket; `tests/` is the contract.

pub mod api;
pub mod assets;
pub mod auth;
pub mod config;
pub mod console_audit;
pub mod ids;
pub mod jwt;
pub mod launcher;
pub mod quota;
pub mod retention;

use std::future::Future;
use std::sync::Arc;

use axum::routing::get;
use axum::Router;
use tokio::net::TcpListener;

pub use config::Config;

/// The state every handler shares. Read-only after startup, apart from the launcher's own
/// bookkeeping (a container runtime, not memory this process mutates).
#[derive(Clone)]
pub struct AppState {
    /// Home, token, listener, UI directory and launcher settings, resolved once.
    pub config: Config,
    /// The backend that starts sessions. [`launcher::NoopLauncher`] unless the deployment
    /// opted in, so handlers never need to branch on "is there a launcher at all".
    pub launcher: Arc<dyn launcher::Launcher>,
}

impl std::fmt::Debug for AppState {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // `Config`'s own Debug is redacted (see `config.rs`); the launcher has no Debug
        // contract on purpose, so it is not printed at all.
        formatter
            .debug_struct("AppState")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl AppState {
    /// Build the shared state, including the configured launcher.
    ///
    /// Fallible because a launcher backend may have startup checks of its own: the
    /// Kubernetes backend refuses to come up without a usable `kubectl`, so a misconfigured
    /// deployment fails here instead of answering 500 to the first `POST /api/sessions`.
    pub fn new(config: Config) -> anyhow::Result<Self> {
        let launcher = launcher::from_config(&config)?;
        Ok(Self { config, launcher })
    }
}

/// The router.
///
/// **Data needs an identity; the page shell does not.** One router with one middleware keeps
/// the rule in a single place: [`auth::authenticate`] lets through `/api/health` and
/// everything that is not under `/api` (the static shell), and requires a valid identity
/// (`token`, `header` or `jwt` mode) for every API path — including paths that do not exist,
/// so the 401/404 difference cannot be used to enumerate routes.
///
/// The shell is public on purpose: a browser cannot load a page that demands a header before
/// any code exists to send one, and the shell is the same bytes for every viewer with no
/// session data in it. Everything a session knows is served by `/api/*`, and a token guards
/// every one of those.
pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/api/health", get(api::health))
        // `POST` is the one route that can start a session; it is a 501 unless the
        // deployment opted into a launcher. `DELETE` stops only sessions this console
        // started (proved by its own launch record), never a container it did not name.
        .route(
            "/api/sessions",
            get(api::list_sessions).post(api::create_session),
        )
        .route(
            "/api/sessions/{id}",
            get(api::session_detail).delete(api::delete_session),
        )
        .route("/api/sessions/{id}/events", get(api::session_events))
        .route(
            "/api/sessions/{id}/messages",
            axum::routing::post(api::send_message),
        )
        .route(
            "/api/sessions/{id}/stop",
            axum::routing::post(api::request_stop),
        )
        .route("/api/retention", get(api::retention_report))
        .route(
            "/api/retention/prune",
            axum::routing::post(api::retention_prune),
        )
        .route("/", get(assets::index))
        .route("/{*path}", get(assets::asset))
        .fallback(not_found)
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            auth::authenticate,
        ))
        .with_state(state)
}

/// An unknown path: JSON under `/api`, a plain 404 for the shell.
///
/// The middleware runs before this, so an unauthenticated caller never learns which of the
/// two it would have been.
async fn not_found(uri: axum::http::Uri) -> axum::response::Response {
    use axum::response::IntoResponse;
    if uri.path().starts_with("/api/") {
        (
            axum::http::StatusCode::NOT_FOUND,
            axum::Json(serde_json::json!({ "error": "no such endpoint" })),
        )
            .into_response()
    } else {
        (axum::http::StatusCode::NOT_FOUND, "not found").into_response()
    }
}

/// Serve until the listener fails.
pub async fn serve(listener: TcpListener, state: Arc<AppState>) -> std::io::Result<()> {
    axum::serve(listener, router(state)).await
}

/// Serve until `shutdown` resolves, then drain in-flight requests.
///
/// The binary passes a signal future; tests pass a channel so a fixture can stop its server
/// without leaking a listener. There is no timeout: the console answers short file reads,
/// so a drain is a millisecond, and a request that hangs is a bug worth seeing.
pub async fn serve_with_shutdown<F>(
    listener: TcpListener,
    state: Arc<AppState>,
    shutdown: F,
) -> std::io::Result<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    axum::serve(listener, router(state))
        .with_graceful_shutdown(shutdown)
        .await
}
