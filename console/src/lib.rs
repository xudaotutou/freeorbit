//! FreeOrbit console: the control plane outside the runtime (ADR 0006).
//!
//! This crate is the HTTP half of the browser console. It is deliberately small and
//! deliberately boring:
//!
//! - **No provider credential.** It never reads a key, names a key or forwards a model call.
//!   The only container holding a provider key is the gateway. A source-hygiene test in
//!   `tests/security.rs` fails if code here ever grows a reference to one.
//! - **No authority derived from what the model writes.** `meta.json` and the transcript are
//!   untrusted content; the console displays them. Liveness is the host's lock, and spend is
//!   the gateway's ledger — not fields this service is allowed to trust.
//! - **Read-mostly.** The only two writes are the two the session crate already exposes:
//!   append one line to `human/inbox.jsonl`, and touch `stop`. No writes to state owned by
//!   the runtime or the model.
//! - **No launcher.** Starting a session is a later task (`Launcher`); this crate does not
//!   exec into an agent, start a container or open a connection to one.
//!
//! Layout:
//!
//! | module | what it owns |
//! |---|---|
//! | [`config`] | environment parsing and the fail-closed token rule |
//! | [`auth`] | bearer-token middleware for every route but `/api/health` |
//! | [`ids`] | session id validation (one path component, never escapes the root) |
//! | [`api`] | the `/api` handlers and their JSON |
//! | [`assets`] | static files from `ui/dist`, with a traversal-proof resolver |
//!
//! The binary is [`main`](../src/main.rs): parse config, bind, print the address, serve.
//! Tests drive the same router over a real TCP socket; `tests/` is the contract.

pub mod api;
pub mod assets;
pub mod auth;
pub mod config;
pub mod ids;

use std::future::Future;
use std::sync::Arc;

use axum::routing::{get, post};
use axum::Router;
use tokio::net::TcpListener;

pub use config::Config;

/// The state every handler shares. Read-only after startup.
#[derive(Debug, Clone)]
pub struct AppState {
    /// Home, token, listener and UI directory, resolved once.
    pub config: Config,
}

impl AppState {
    pub fn new(config: Config) -> Self {
        Self { config }
    }
}

/// The router.
///
/// **Data needs a token; the page shell does not.** One router with one middleware keeps the
/// rule in a single place: [`auth::require_token`] lets through `/api/health` and everything
/// that is not under `/api` (the static shell), and demands a bearer token for every API
/// path — including paths that do not exist, so the 401/404 difference cannot be used to
/// enumerate routes.
///
/// The shell is public on purpose: a browser cannot load a page that demands a header before
/// any code exists to send one, and the shell is the same bytes for every viewer with no
/// session data in it. Everything a session knows is served by `/api/*`, and a token guards
/// every one of those.
pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/api/health", get(api::health))
        .route("/api/sessions", get(api::list_sessions))
        .route("/api/sessions/{id}", get(api::session_detail))
        .route("/api/sessions/{id}/events", get(api::session_events))
        .route("/api/sessions/{id}/messages", post(api::send_message))
        .route("/api/sessions/{id}/stop", post(api::request_stop))
        .route("/", get(assets::index))
        .route("/{*path}", get(assets::asset))
        .fallback(not_found)
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            auth::require_token,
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
