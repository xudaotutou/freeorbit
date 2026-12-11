//! The gateway client: one HTTP POST to the loopback credential gateway.
//!
//! This process holds no credential and sends none. It addresses the gateway by name
//! (`/mcp/<server>/<tool>`), the gateway finds that server's URL and key in its own
//! environment, and the upstream request is made from there. A model command that runs
//! this binary can spend tokens on an external tool; it cannot read the token.

use crate::config::GatewayAddr;
use crate::jsonrpc;
use std::time::Duration;

/// A name that can be a path segment without escaping.
///
/// The catalog is operator-controlled, so refusing an exotic name here is a clear early
/// error rather than a percent-encoding mismatch with the gateway's env-var derivation.
pub fn is_path_safe(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// The URL one call goes to. Plain HTTP on purpose: the gateway shares the agent's
/// network namespace and has no TLS listener (ADR 0003).
pub fn url(addr: &GatewayAddr, server: &str, tool: &str) -> String {
    format!("http://{}/mcp/{}/{}", addr.authority(), server, tool)
}

/// The sentence for a non-2xx gateway response: the gateway's own message when it sent one,
/// otherwise the status. Never the request body (it holds tool arguments) and never a key.
pub fn gateway_failure(server: &str, tool: &str, status: u16, body: &str) -> String {
    let detail = match jsonrpc::remote_error(body) {
        Some(error) => error.message,
        None => format!("the gateway answered HTTP {status}"),
    };
    format!("MCP call {server}/{tool} failed (HTTP {status}): {detail}")
}

/// The sentence for a connection-level failure.
pub fn transport_failure(addr: &GatewayAddr, timed_out: bool, detail: &str) -> String {
    if timed_out {
        format!(
            "timed out calling the MCP gateway at {} ({detail}); raise ORBIT_MCP_TIMEOUT_MS \
             if the tool legitimately takes longer",
            addr.authority()
        )
    } else {
        format!(
            "cannot reach the MCP gateway at {}: {detail} (is the credential gateway running?)",
            addr.authority()
        )
    }
}

/// What a successful HTTP response means to the caller.
///
/// A 2xx carrying a JSON-RPC error is a protocol failure, not a result: printing it as if
/// it were output would make a model treat `{"error":...}` as tool content.
pub fn success_body(server: &str, tool: &str, body: &str) -> Result<String, String> {
    match jsonrpc::remote_error(body) {
        Some(error) => {
            let code = error
                .code
                .map(|code| format!(" (JSON-RPC code {code})"))
                .unwrap_or_default();
            Err(format!(
                "MCP server {server} returned an error for {tool}: {}{code}",
                error.message
            ))
        }
        None => Ok(body.to_string()),
    }
}

/// Whether a transport failure was the socket timeout.
///
/// ureq classifies timeouts as `ErrorKind::Io` (a socket read/write that did not finish),
/// so the classification alone cannot tell "refused" from "too slow"; the underlying
/// `io::Error` can. This is what makes the message name ORBIT_MCP_TIMEOUT_MS only when the
/// timeout was actually the problem.
fn is_timeout(transport: &ureq::Transport) -> bool {
    use std::error::Error as _;
    let source = match transport.source() {
        Some(source) => source,
        None => return false,
    };
    let io = match source.downcast_ref::<std::io::Error>() {
        Some(io) => io,
        None => return false,
    };
    matches!(
        io.kind(),
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
    )
}

/// Perform one `tools/call` through the gateway. `Ok` is the response body as the upstream
/// sent it (or the gateway's error text, turned into a sentence); `Err` is a complete,
/// printable explanation.
pub fn call(
    addr: &GatewayAddr,
    timeout_ms: u64,
    server: &str,
    tool: &str,
    body: &str,
) -> Result<String, String> {
    let target = url(addr, server, tool);
    let timeout = Duration::from_millis(timeout_ms);
    let agent = ureq::AgentBuilder::new().timeout(timeout).build();
    match agent
        .post(&target)
        .set("content-type", "application/json")
        .set("accept", "application/json, text/event-stream")
        .send_string(body)
    {
        Ok(response) => {
            let status = response.status();
            let text = response
                .into_string()
                .map_err(|error| format!("reading the MCP gateway's response failed: {error}"))?;
            if (200..300).contains(&status) {
                success_body(server, tool, &text)
            } else {
                Err(gateway_failure(server, tool, status, &text))
            }
        }
        // ureq reports every HTTP status >= 400 as an error; the body still carries the
        // gateway's JSON message, which is what the caller needs to see.
        Err(ureq::Error::Status(status, response)) => {
            let text = response.into_string().unwrap_or_default();
            Err(gateway_failure(server, tool, status, &text))
        }
        Err(ureq::Error::Transport(transport)) => {
            let detail = match transport.message() {
                Some(message) => format!("{}, {message}", transport.kind()),
                None => transport.kind().to_string(),
            };
            Err(transport_failure(addr, is_timeout(&transport), &detail))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr() -> GatewayAddr {
        GatewayAddr {
            host: "127.0.0.1".into(),
            port: 18990,
        }
    }

    #[test]
    fn path_safe_names_are_conservative() {
        assert!(is_path_safe("github"));
        assert!(is_path_safe("search_code"));
        assert!(is_path_safe("my-server.v2"));
        assert!(!is_path_safe(""));
        assert!(!is_path_safe("has space"));
        assert!(!is_path_safe("../etc"));
        assert!(!is_path_safe("slash/inside"));
    }

    #[test]
    fn the_url_is_the_documented_one() {
        assert_eq!(
            url(&addr(), "github", "search_code"),
            "http://127.0.0.1:18990/mcp/github/search_code"
        );
    }

    #[test]
    fn a_gateway_error_message_is_used_verbatim() {
        let message = gateway_failure(
            "github",
            "search_code",
            404,
            r#"{"error":{"message":"MCP server 'github' is not configured"}}"#,
        );
        assert!(message.contains("HTTP 404"), "{message}");
        assert!(message.contains("is not configured"), "{message}");
        let bare = gateway_failure("x", "y", 500, "<html>oops</html>");
        assert_eq!(
            bare,
            "MCP call x/y failed (HTTP 500): the gateway answered HTTP 500"
        );
    }

    #[test]
    fn a_jsonrpc_error_in_a_2xx_is_not_output() {
        let error = success_body(
            "github",
            "search_code",
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"no such tool"}}"#,
        )
        .unwrap_err();
        assert!(error.contains("no such tool"), "{error}");
        assert!(error.contains("-32601"), "{error}");
        let ok = success_body("github", "search_code", r#"{"result":{"content":[]}}"#);
        assert_eq!(ok.unwrap(), r#"{"result":{"content":[]}}"#);
    }

    #[test]
    fn transport_failures_name_the_gateway_and_the_timeout() {
        let unreachable = transport_failure(&addr(), false, "connection refused");
        assert!(unreachable.contains("127.0.0.1:18990"), "{unreachable}");
        assert!(unreachable.contains("credential gateway"), "{unreachable}");
        let timeout = transport_failure(&addr(), true, "timeout");
        assert!(timeout.contains("ORBIT_MCP_TIMEOUT_MS"), "{timeout}");
    }
}
