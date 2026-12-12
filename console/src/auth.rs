//! Authentication: who is calling, and what may they see.
//!
//! The console is a control plane, so the default for **data** is deny: a request to
//! `/api/*` is allowed only when it carries an identity this deployment accepts. The identity
//! source is one of three modes (`LIMES_CONSOLE_AUTH`):
//!
//! | mode | where the identity comes from | fail-closed rule |
//! |---|---|---|
//! | `token` (default) | `Authorization: Bearer <LIMES_CONSOLE_TOKEN>` | the token is required and must match |
//! | `header` | a trusted proxy's `LIMES_CONSOLE_USER_HEADER` (`X-Forwarded-User`) | **loopback listeners only**; an optional shared secret proves the proxy sent it |
//! | `jwt` | an HS256 JWT from an SSO issuer | signature, `exp`, `nbf`, `iss`, `aud` are verified |
//!
//! Every mode produces the same [`Identity`] (`user`, `admin`), which the API uses for
//! ownership and for the administrator-only endpoints. That is deliberate: the handlers do
//! not branch on the auth mode, so a new mode cannot introduce a second authorization code
//! path.
//!
//! Two things are exempt, both because they carry no session data:
//!
//! - `GET /api/health`, a constant for a load balancer or `curl`;
//! - everything that is not under `/api` — the page shell (the HTML and the built script),
//!   which a browser must be able to fetch *before* it has any code to send a token with.
//!
//! The middleware covers paths that do not exist too, so an unauthenticated caller cannot
//! tell 401 from 404 and enumerate the API.
//!
//! No other channel authenticates: not a query parameter, not a cookie. The page asks for the
//! token once and keeps it in `sessionStorage`. In `header` mode the console sits behind a
//! proxy that has already authenticated the person; in `jwt` mode an SSO issuer has.

use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::header::{AUTHORIZATION, WWW_AUTHENTICATE};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::json;

use crate::config::{AuthMode, AuthSettings};
use crate::jwt::{self, JwtPolicy};
use crate::AppState;

/// The one API path that needs no token: a constant `{"ok":true}` for liveness checks.
pub const PUBLIC_PATH: &str = "/api/health";

/// Who the caller is, after authentication. Handlers read this from the request extensions;
/// they never look at the raw headers themselves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    /// The user name the deployment says this caller is.
    pub user: String,
    /// Whether the caller may see every session and use the administrator endpoints.
    pub admin: bool,
}

impl Identity {
    pub fn new(user: impl Into<String>, admin: bool) -> Self {
        Self {
            user: user.into(),
            admin,
        }
    }
}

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

/// The middleware: pass the health probe and the page shell through, authenticate everything
/// else, and attach the resulting [`Identity`] to the request.
pub async fn authenticate(
    State(state): State<Arc<AppState>>,
    mut request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path();
    if path == PUBLIC_PATH || is_shell(path) {
        return next.run(request).await;
    }
    let settings = &state.config.auth;
    let identity = match settings.mode {
        AuthMode::Token => token_identity(settings, request.headers()),
        AuthMode::Header => header_identity(settings, request.headers()),
        AuthMode::Jwt => jwt_identity(settings, request.headers()),
    };
    match identity {
        Ok(identity) => {
            request.extensions_mut().insert(identity);
            next.run(request).await
        }
        Err(failure) => failure.into_response(),
    }
}

/// `token` mode: the shared bearer token, which is the single-user deployment's administrator.
fn token_identity(settings: &AuthSettings, headers: &HeaderMap) -> Result<Identity, Unauthorized> {
    match bearer_token(headers) {
        Some(token) if constant_time_eq(token.as_bytes(), settings.token.as_bytes()) => {
            Ok(Identity::new(settings.token_user.clone(), true))
        }
        _ => Err(Unauthorized::bearer("missing or invalid bearer token")),
    }
}

/// `header` mode: the user name a trusted proxy set, optionally proved by a shared secret.
///
/// The console only accepts this mode on a loopback listener (checked at startup in
/// [`crate::config`]), so the proxy is the only thing that can set the header in the first
/// place. The optional proxy secret narrows it further: a process on the same host that is
/// not the proxy cannot impersonate a user by setting the user header alone.
fn header_identity(settings: &AuthSettings, headers: &HeaderMap) -> Result<Identity, Unauthorized> {
    if let Some(expected) = settings.proxy_secret.as_deref() {
        let supplied = headers
            .get(settings.proxy_secret_header.as_str())
            .and_then(|value| value.to_str().ok());
        let ok = supplied
            .map(|secret| constant_time_eq(secret.as_bytes(), expected.as_bytes()))
            .unwrap_or(false);
        if !ok {
            return Err(Unauthorized::plain(format!(
                "missing or invalid `{}` header",
                settings.proxy_secret_header
            )));
        }
    }

    let user = headers
        .get(settings.user_header.as_str())
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .unwrap_or("");
    if user.is_empty() {
        return Err(Unauthorized::plain(format!(
            "missing `{}` header",
            settings.user_header
        )));
    }
    // The header's value becomes a file's content and an environment value downstream, so it
    // is validated with the same rules as a configured user name.
    crate::config::validate_user_name(user, &settings.user_header)
        .map_err(|error| Unauthorized::plain(error.to_string()))?;

    let admin = settings.admin_user.as_deref() == Some(user);
    Ok(Identity::new(user, admin))
}

/// `jwt` mode: verify the HS256 token and take the subject as the user name.
fn jwt_identity(settings: &AuthSettings, headers: &HeaderMap) -> Result<Identity, Unauthorized> {
    let Some(secret) = settings.jwt_secret.as_deref() else {
        // Configuration refuses `jwt` mode without a secret, so this is a bug in building the
        // configuration rather than a client error — but fail closed all the same.
        return Err(Unauthorized::bearer(
            "jwt mode is not configured with a secret",
        ));
    };
    let Some(token) = bearer_token(headers) else {
        return Err(Unauthorized::bearer("missing or invalid bearer token"));
    };
    let policy = JwtPolicy {
        secret: secret.as_bytes(),
        issuer: settings.jwt_issuer.as_deref(),
        audience: settings.jwt_audience.as_deref(),
        admin_role: settings.admin_role.as_str(),
    };
    let verified = jwt::verify_hs256(token, &policy, jwt::now_seconds())
        .map_err(|error| Unauthorized::bearer(format!("invalid token: {error}")))?;
    crate::config::validate_user_name(&verified.subject, "`sub`")
        .map_err(|error| Unauthorized::bearer(error.to_string()))?;
    Ok(Identity::new(verified.subject, verified.admin))
}

/// A 401 with one JSON error shape the UI can show.
#[derive(Debug)]
struct Unauthorized {
    message: String,
    /// Whether to add the `WWW-Authenticate: Bearer` challenge (the bearer-credential modes).
    challenge: bool,
}

impl Unauthorized {
    fn bearer(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            challenge: true,
        }
    }

    fn plain(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            challenge: false,
        }
    }
}

impl IntoResponse for Unauthorized {
    fn into_response(self) -> Response {
        let mut response = (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": self.message })),
        )
            .into_response();
        if self.challenge {
            response
                .headers_mut()
                .insert(WWW_AUTHENTICATE, HeaderValue::from_static(SCHEME));
        }
        response
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(AUTHORIZATION, HeaderValue::from_str(value).unwrap());
        headers
    }

    fn header(name: &str, value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
            HeaderValue::from_str(value).unwrap(),
        );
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

    #[test]
    fn token_mode_yields_the_configured_administrator() {
        let settings = AuthSettings::token_mode_for("t0ken", "alice");
        assert_eq!(
            token_identity(&settings, &headers("Bearer t0ken")).unwrap(),
            Identity::new("alice", true)
        );
        assert!(
            token_identity(&settings, &headers("Bearer wrong")).is_err(),
            "a wrong token is refused"
        );
        assert!(token_identity(&settings, &HeaderMap::new()).is_err());
    }

    #[test]
    fn header_mode_takes_the_user_from_the_header_and_checks_the_proxy_secret() {
        let settings = AuthSettings::header_mode_with(
            "X-Forwarded-User",
            Some("proxy-secret".to_string()),
            "X-Proxy-Secret",
            Some("root".to_string()),
        );
        // No proxy secret: refused even with a user header.
        assert!(header_identity(&settings, &header("X-Forwarded-User", "alice")).is_err());

        let mut headers = header("X-Forwarded-User", "alice");
        headers.insert(
            axum::http::HeaderName::from_static("x-proxy-secret"),
            HeaderValue::from_static("proxy-secret"),
        );
        assert_eq!(
            header_identity(&settings, &headers).unwrap(),
            Identity::new("alice", false)
        );

        // The configured administrator is promoted.
        let mut admin = header("X-Forwarded-User", "root");
        admin.insert(
            axum::http::HeaderName::from_static("x-proxy-secret"),
            HeaderValue::from_static("proxy-secret"),
        );
        assert!(header_identity(&settings, &admin).unwrap().admin);

        // A wrong secret is refused.
        let mut wrong = header("X-Forwarded-User", "alice");
        wrong.insert(
            axum::http::HeaderName::from_static("x-proxy-secret"),
            HeaderValue::from_static("not-the-secret"),
        );
        assert!(header_identity(&settings, &wrong).is_err());
    }
}
