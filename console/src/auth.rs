//! Bearer-token authentication for everything except the health probe.
//!
//! The console is a control plane, so the default for **data** is deny: a request to
//! `/api/*` is allowed only when it carries `Authorization: Bearer <ORBIT_CONSOLE_TOKEN>`.
//! Two things are exempt, both because they carry no session data:
//!
//! - `GET /api/health`, a constant for a load balancer or `curl`;
//! - everything that is not under `/api` — the page shell (the HTML and the built script),
//!   which a browser must be able to fetch *before* it has any code to send a token with.
//!
//! The middleware covers paths that do not exist too, so an unauthenticated caller cannot
//! tell 401 from 404 and enumerate the API.
//!
//! No other channel authenticates: not a query parameter, not a cookie. The page asks for
//! the token once and keeps it in `sessionStorage`; a deployment behind an SSO proxy can
//! have the proxy inject the header instead.

use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::header::{AUTHORIZATION, WWW_AUTHENTICATE};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::json;

use crate::AppState;

/// The one API path that needs no token: a constant `{"ok":true}` for liveness checks.
pub const PUBLIC_PATH: &str = "/api/health";

/// Whether a path is part of the page shell rather than the data API.
///
/// Everything outside `/api` is the shell: the HTML and the built script, identical for
/// every viewer. A browser has to be able to fetch those before it can hold a token.
pub fn is_shell(path: &str) -> bool {
    !path.starts_with("/api/")
}

/// The scheme, case-insensitively as HTTP requires.
const SCHEME: &str = "Bearer";

/// Extract the bearer token from an `Authorization` header.
///
/// Rejects a missing header, a different scheme, a missing token and anything with extra
/// parts. Comparisons use [`constant_time_eq`] afterwards; this function only parses.
pub fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(AUTHORIZATION)?.to_str().ok()?;
    let mut parts = value.split_whitespace();
    let scheme = parts.next()?;
    if !scheme.eq_ignore_ascii_case(SCHEME) {
        return None;
    }
    let token = parts.next()?;
    if parts.next().is_some() {
        // "Bearer a b" is a malformed header, not a token with a space in it.
        return None;
    }
    Some(token)
}

/// Compare two byte strings without returning early on the first mismatch.
///
/// Length is not hidden: a token's length is not the secret, its value is, and this code
/// is not on a path where an attacker can time length alone into a guess. The loop keeps
/// the per-byte work constant so a wrong-prefix guess cannot be distinguished.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut difference = 0u8;
    for (left, right) in a.iter().zip(b.iter()) {
        difference |= left ^ right;
    }
    difference == 0
}

/// The middleware: pass the health probe through, require the bearer token for everything
/// else, and answer 401 with a `WWW-Authenticate` challenge when it is missing or wrong.
pub async fn require_token(
    State(state): State<Arc<AppState>>,
    request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path();
    if path == PUBLIC_PATH || is_shell(path) {
        return next.run(request).await;
    }
    match bearer_token(request.headers()) {
        Some(token) if constant_time_eq(token.as_bytes(), state.config.token.as_bytes()) => {
            next.run(request).await
        }
        _ => unauthorized(),
    }
}

/// One 401 shape for every protected surface: a JSON error the UI can show, plus the HTTP
/// challenge a well-behaved client expects.
fn unauthorized() -> Response {
    let mut response = (
        StatusCode::UNAUTHORIZED,
        Json(json!({ "error": "missing or invalid bearer token" })),
    )
        .into_response();
    response
        .headers_mut()
        .insert(WWW_AUTHENTICATE, HeaderValue::from_static(SCHEME));
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(AUTHORIZATION, HeaderValue::from_str(value).unwrap());
        headers
    }

    #[test]
    fn a_well_formed_bearer_header_yields_the_token() {
        assert_eq!(bearer_token(&headers("Bearer s3cret")), Some("s3cret"));
        assert_eq!(bearer_token(&headers("bearer s3cret")), Some("s3cret"));
        assert_eq!(bearer_token(&headers("BEARER   s3cret")), Some("s3cret"));
        assert_eq!(
            bearer_token(&headers("Bearer s3cret-1_2.3")),
            Some("s3cret-1_2.3")
        );
    }

    #[test]
    fn malformed_and_foreign_headers_are_refused() {
        let empty = HeaderMap::new();
        assert_eq!(bearer_token(&empty), None);
        assert_eq!(
            bearer_token(&headers("s3cret")),
            None,
            "a bare token is not a bearer header"
        );
        assert_eq!(bearer_token(&headers("Basic dXNlcjpwYXNz")), None);
        assert_eq!(
            bearer_token(&headers("Bearer")),
            None,
            "the scheme alone is not enough"
        );
        assert_eq!(
            bearer_token(&headers("Bearer a b")),
            None,
            "extra parts are malformed"
        );
    }

    #[test]
    fn constant_time_comparison_is_correct() {
        assert!(constant_time_eq(b"same", b"same"));
        assert!(constant_time_eq(b"", b""));
        assert!(!constant_time_eq(b"same", b"other"));
        assert!(!constant_time_eq(b"prefix", b"prefix-long"));
        assert!(!constant_time_eq(b"a", b"b"));
    }
}
