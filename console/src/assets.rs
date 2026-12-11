//! Serving the built UI (`ui/dist`) — or saying, in one line, that it was never built.
//!
//! The front end is a static ES module (`docs/ui-spike.md`): `index.html` plus `app.js`, no
//! bundler, no Node in production. So serving it is a file read behind the same auth
//! middleware as the API.
//!
//! The path handling is deliberately paranoid. A URL path is attacker-controlled input, and
//! `/../` is the oldest trick against a static server, so a request is only served when:
//!
//! 1. it splits into plain, non-hidden segments (no `..`, no `.`, no separators after
//!    percent-decoding, no backslashes, no NUL);
//! 2. the joined path, canonicalized (symlinks followed), still lies under `ui/dist`; and
//! 3. it names a regular file.
//!
//! Missing `ui/dist` is not an error on `/`: the API is the product, the UI is an artifact
//! `make ui` produces, and a deploy that has not built it should still answer with a line
//! that says so.

use std::path::Path;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path as UrlPath, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::json;

use crate::AppState;

/// `GET /` — the UI's `index.html`, or a one-line note when the UI is not built.
pub async fn index(State(state): State<Arc<AppState>>) -> Response {
    serve(&state, "")
}

/// `GET /{*path}` — every other static asset.
///
/// An unknown `/api/...` path is answered as an API error (`{"error": ...}`), not as a
/// missing file: it is the same catch-all route, but a client calling the API should not
/// have to parse a plain-text static-file 404.
pub async fn asset(State(state): State<Arc<AppState>>, UrlPath(path): UrlPath<String>) -> Response {
    let trimmed = path.trim_start_matches('/');
    if trimmed == "api" || trimmed.starts_with("api/") {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "no such endpoint" })),
        )
            .into_response();
    }
    serve(&state, &path)
}

fn serve(state: &AppState, requested: &str) -> Response {
    let root = &state.config.ui_dist;
    let wants_index = requested.trim_matches('/').is_empty();

    if !root.is_dir() {
        return if wants_index {
            // One line, and it says what to run. The API still works without a UI.
            text(
                StatusCode::OK,
                format!(
                    "orbit console: no UI build at {} — run `make ui` to build it; \
                     the JSON API is at /api/*.\n",
                    root.display()
                ),
            )
        } else {
            text(
                StatusCode::NOT_FOUND,
                format!("orbit console: no UI build at {}\n", root.display()),
            )
        };
    }

    let relative = match safe_relative_path(requested) {
        Ok(relative) => relative,
        Err(message) => return text(StatusCode::BAD_REQUEST, format!("{message}\n")),
    };

    match resolve_within(root, &relative) {
        Some(path) => match std::fs::read(&path) {
            Ok(bytes) => file_response(&path, bytes),
            Err(_) => not_found(&relative),
        },
        None => not_found(&relative),
    }
}

/// Turn a URL path into a relative path made only of plain segments.
///
/// Returns the file to serve, with `index.html` for the bare root. Refuses anything that is
/// not obviously a file under the UI directory; the caller turns the message into a 400.
fn safe_relative_path(requested: &str) -> Result<String, String> {
    let trimmed = requested.trim_start_matches('/');
    if trimmed.is_empty() {
        return Ok("index.html".to_string());
    }
    if trimmed.contains('\0') {
        return Err("rejected: the path contains a NUL byte".to_string());
    }
    if trimmed.contains('\\') {
        return Err("rejected: the path contains a backslash".to_string());
    }
    for segment in trimmed.split('/') {
        if segment.is_empty() {
            return Err("rejected: the path has an empty segment".to_string());
        }
        if segment == "." || segment == ".." {
            return Err("rejected: the path contains a dot segment".to_string());
        }
        if segment.starts_with('.') {
            return Err("rejected: the path contains a hidden segment".to_string());
        }
    }
    Ok(trimmed.to_string())
}

/// Resolve `relative` under `root`, following symlinks and refusing anything that escapes.
fn resolve_within(root: &Path, relative: &str) -> Option<std::path::PathBuf> {
    let root = root.canonicalize().ok()?;
    let candidate = root.join(relative).canonicalize().ok()?;
    if !candidate.starts_with(&root) {
        return None;
    }
    if !candidate.is_file() {
        return None;
    }
    Some(candidate)
}

fn not_found(relative: &str) -> Response {
    text(StatusCode::NOT_FOUND, format!("not found: /{relative}\n"))
}

fn text(status: StatusCode, body: String) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        body,
    )
        .into_response()
}

fn file_response(path: &Path, bytes: Vec<u8>) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type(path))
        .header("x-content-type-options", "nosniff")
        .header(header::CACHE_CONTROL, "no-cache")
        .body(Body::from(bytes))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// The MIME type for one of the files a luna build produces.
///
/// A small table rather than a crate: the front end is one HTML file and one JS module, and
/// an unknown extension falling back to `application/octet-stream` is safer than sniffing.
fn content_type(path: &Path) -> &'static str {
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    match extension.as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" | "map" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "ico" => "image/x-icon",
        "wasm" => "application/wasm",
        "woff2" => "font/woff2",
        "txt" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_paths_resolve_and_the_root_is_the_index() {
        assert_eq!(safe_relative_path("").unwrap(), "index.html");
        assert_eq!(safe_relative_path("/").unwrap(), "index.html");
        assert_eq!(safe_relative_path("app.js").unwrap(), "app.js");
        assert_eq!(
            safe_relative_path("/assets/app.js").unwrap(),
            "assets/app.js"
        );
        assert_eq!(safe_relative_path("/a/b/c.css").unwrap(), "a/b/c.css");
    }

    #[test]
    fn escaping_paths_are_refused() {
        for path in [
            "..",
            "../Cargo.toml",
            "/../Cargo.toml",
            "a/../../b",
            "a/./b",
            "/.env",
            "a//b",
            "a/",
            "..\\windows",
            "a\\b",
            "a\0b",
        ] {
            assert!(
                safe_relative_path(path).is_err(),
                "{path:?} must not be served"
            );
        }
    }

    #[test]
    fn content_types_cover_the_build_output() {
        assert_eq!(
            content_type(Path::new("index.html")),
            "text/html; charset=utf-8"
        );
        assert_eq!(
            content_type(Path::new("app.js")),
            "text/javascript; charset=utf-8"
        );
        assert_eq!(content_type(Path::new("app.wasm")), "application/wasm");
        assert_eq!(content_type(Path::new("noext")), "application/octet-stream");
    }
}
