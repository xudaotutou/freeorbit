//! Session id validation for ids that arrive over HTTP.
//!
//! A session id comes from outside the program — it is a URL path segment — and it is
//! joined onto `$ORBIT_HOME/sessions` to find a directory. `..`, an encoded separator or an
//! absolute path would leave that root, so the id is checked before any filesystem call.
//! The rules are the host's (`host/src/sessions.rs`, `validate_id`), restated here because
//! the console cannot depend on the host crate: that crate embeds wasmtime, and a control
//! plane must not. They are deliberately at least as strict as the writer's rules, so
//! everything the host writes is reachable and nothing else is.
//!
//! Percent-decoding happens before this runs: axum's `Path` extractor decodes `%2f` into
//! `/`, so `/api/sessions/..%2f..%2fetc/events` really does reach with `../../etc` and is
//! rejected here. The router's own segment matching is not trusted as validation.

/// The longest id the host writes; a longer one is not a session.
pub const MAX_ID_LEN: usize = 128;

/// Why an id was refused, in words safe to return to a client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidSessionId {
    message: String,
}

impl InvalidSessionId {
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl std::fmt::Display for InvalidSessionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for InvalidSessionId {}

/// Accept an id only when it is exactly one ordinary path component.
///
/// Refused: empty and blank ids, anything over [`MAX_ID_LEN`] bytes, either path separator,
/// `..` anywhere, a leading dot (hidden files and the legacy `.lock`), control characters,
/// and a NUL. Everything else — letters, digits, `-`, `_` and anything else a filesystem
/// allows — is fine, because these ids were never validated beyond "one component" when
/// they were created.
pub fn validate_session_id(id: &str) -> Result<(), InvalidSessionId> {
    if id.is_empty() {
        return Err(invalid("a session id must not be empty"));
    }
    if id.trim().is_empty() {
        return Err(invalid("a session id must not be blank"));
    }
    if id.len() > MAX_ID_LEN {
        return Err(invalid(&format!(
            "a session id must be at most {MAX_ID_LEN} bytes"
        )));
    }
    if id.contains('/') || id.contains('\\') {
        return Err(invalid(
            "a session id must not contain a path separator (after decoding)",
        ));
    }
    if id.contains("..") {
        return Err(invalid(
            "a session id must not contain \"..\" (that would leave the sessions root)",
        ));
    }
    if id.starts_with('.') {
        return Err(invalid(
            "a session id must not start with a dot (that names a hidden file)",
        ));
    }
    if id.chars().any(char::is_control) || id.contains('\0') {
        return Err(invalid("a session id must not contain control characters"));
    }
    Ok(())
}

fn invalid(message: &str) -> InvalidSessionId {
    InvalidSessionId {
        message: message.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordinary_ids_are_accepted() {
        for id in [
            "demo",
            "s1765400000-1234",
            "probe",
            "a_b-c.d",
            "session with spaces",
            "ümlaut",
        ] {
            assert!(
                validate_session_id(id).is_ok(),
                "{id:?} is one path component and must be accepted"
            );
        }
    }

    #[test]
    fn escaping_and_reserved_ids_are_refused() {
        for id in [
            "",
            " ",
            "\t",
            "..",
            "../../etc",
            "..%2f..%2fetc",
            "/etc",
            "a/b",
            "a\\b",
            ".hidden",
            "..\\..\\windows",
            "a\0b",
            "line\nbreak",
            &"x".repeat(129),
        ] {
            assert!(
                validate_session_id(id).is_err(),
                "{id:?} must be refused (it could leave the sessions root or name a file)"
            );
        }
    }

    #[test]
    fn the_reason_is_readable() {
        // A bare parent link is refused for the traversal rule itself.
        let error = validate_session_id("..").unwrap_err();
        assert!(error.message().contains(".."));
        // A separator is caught first, and the message says so.
        let error = validate_session_id("../etc").unwrap_err();
        assert!(error.message().contains("separator"));
        assert!(!error.to_string().is_empty());
    }
}
