//! The credential gateway.
//!
//! The sandbox runs the model's commands, so anything inside it is reachable by those
//! commands: environment, memory, files. The provider key therefore lives here, in a
//! process the sandbox shares a network namespace with but no filesystem, no pid space
//! and no environment. The agent talks to `127.0.0.1:PORT/v1/...`; this process adds the
//! credential and forwards the request unchanged.
//!
//! It is deliberately not in the action path: it never runs commands, never decides what
//! a command may do, and never inspects the transcript. It forwards HTTP and nothing else.
//!
//! Configuration (all from the environment of this process):
//!   ORBIT_API_KEY or ORBIT_GATEWAY_KEY_FILE   the credential, required
//!   ORBIT_API_BASE                            provider base, e.g. https://api.openai.com/v1
//!   ORBIT_API_STYLE                           openai (default) or anthropic
//!   ORBIT_API_TAGS                            comma separated; injected into the body
//!   ORBIT_ANTHROPIC_VERSION                   default 2023-06-01
//!   ORBIT_GATEWAY_LISTEN                      default 127.0.0.1:18990
//!   ORBIT_GATEWAY_UPSTREAM_TIMEOUT            seconds, default 340
//!   ORBIT_GATEWAY_EXIT_FILE                   exit when this file appears (one session
//!                                             per Pod: the gateway must not outlive it)
//!
//! Contract:
//!   POST /v1/chat/completions, POST /v1/messages, GET /v1/models  -> forwarded
//!   GET  /health                                                 -> {"ok":true,...}
//!   anything else                                                -> 404
//! Upstream status and body are passed through unchanged, including 429: retrying is the
//! agent's business, and doing it in two places would double the wait.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::Duration;

const MAX_BODY: usize = 16 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq)]
enum Style {
    OpenAi,
    Anthropic,
}

impl Style {
    fn as_str(self) -> &'static str {
        match self {
            Style::OpenAi => "openai",
            Style::Anthropic => "anthropic",
        }
    }
}

#[derive(Clone)]
struct Config {
    key: String,
    base: String,
    style: Style,
    tags: Vec<String>,
    anthropic_version: String,
    timeout: Duration,
    /// Exit once this file exists. A sidecar that lives forever turns every one-shot Pod
    /// into a Pod that never completes, so the agent's end has to be visible to it.
    exit_file: Option<std::path::PathBuf>,
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

fn load_config() -> Result<(Config, String), String> {
    let key = match (env("ORBIT_API_KEY"), env("ORBIT_GATEWAY_KEY_FILE")) {
        (Some(k), _) => k.trim().to_string(),
        (None, Some(path)) => std::fs::read_to_string(&path)
            .map_err(|e| format!("reading ORBIT_GATEWAY_KEY_FILE {path}: {e}"))?
            .trim()
            .to_string(),
        (None, None) => {
            return Err(
                "no credential: set ORBIT_API_KEY (or ORBIT_GATEWAY_KEY_FILE) for the gateway"
                    .to_string(),
            )
        }
    };
    if key.is_empty() {
        return Err("the credential is empty".to_string());
    }
    let style = match env("ORBIT_API_STYLE").as_deref() {
        Some("anthropic") => Style::Anthropic,
        Some("openai") => Style::OpenAi,
        _ => {
            let base = env("ORBIT_API_BASE").unwrap_or_default();
            if base.contains("anthropic") {
                Style::Anthropic
            } else {
                Style::OpenAi
            }
        }
    };
    let base = env("ORBIT_API_BASE").unwrap_or_else(|| match style {
        Style::Anthropic => "https://api.anthropic.com/v1".to_string(),
        Style::OpenAi => "https://api.openai.com/v1".to_string(),
    });
    let tags = env("ORBIT_API_TAGS")
        .map(|t| {
            t.split(',')
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let listen = env("ORBIT_GATEWAY_LISTEN").unwrap_or_else(|| "127.0.0.1:18990".to_string());
    let timeout = env("ORBIT_GATEWAY_UPSTREAM_TIMEOUT")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(340);
    Ok((
        Config {
            key,
            base: base.trim_end_matches('/').to_string(),
            style,
            tags,
            anthropic_version: env("ORBIT_ANTHROPIC_VERSION")
                .unwrap_or_else(|| "2023-06-01".to_string()),
            timeout: Duration::from_secs(timeout),
            exit_file: env("ORBIT_GATEWAY_EXIT_FILE").map(std::path::PathBuf::from),
        },
        listen,
    ))
}

struct Request {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

fn read_request(stream: &mut BufReader<TcpStream>) -> Result<Request, String> {
    let mut line = String::new();
    if stream.read_line(&mut line).map_err(|e| e.to_string())? == 0 {
        return Err("empty request".to_string());
    }
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("/").to_string();
    if method.is_empty() || path.is_empty() {
        return Err(format!("malformed request line: {line:?}"));
    }

    let mut headers = Vec::new();
    loop {
        let mut h = String::new();
        if stream.read_line(&mut h).map_err(|e| e.to_string())? == 0 {
            return Err("truncated headers".to_string());
        }
        let h = h.trim_end_matches(['\r', '\n']);
        if h.is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
        if headers.len() > 128 {
            return Err("too many headers".to_string());
        }
    }

    let length = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.parse::<usize>().ok())
        .unwrap_or(0);
    if length > MAX_BODY {
        return Err(format!("request body too large ({length} bytes)"));
    }
    let mut body = vec![0u8; length];
    if length > 0 {
        stream.read_exact(&mut body).map_err(|e| e.to_string())?;
    }
    Ok(Request {
        method,
        path,
        headers,
        body,
    })
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        429 => "Too Many Requests",
        502 => "Bad Gateway",
        504 => "Gateway Timeout",
        _ => "OK",
    }
}

fn respond(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &[u8],
) -> std::io::Result<()> {
    let head = format!(
        "HTTP/1.1 {status} {}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        reason(status),
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

fn error_body(message: &str) -> Vec<u8> {
    serde_json::json!({ "error": { "message": message } })
        .to_string()
        .into_bytes()
}

/// Where an incoming agent path lands on the provider. The agent is pointed at
/// `<gateway>/v1`, so `/v1/chat/completions` becomes `<base>/chat/completions`.
fn upstream_url(base: &str, path: &str) -> String {
    let suffix = if let Some(rest) = path.strip_prefix("/v1/") {
        format!("/{rest}")
    } else if path == "/v1" {
        String::new()
    } else {
        path.to_string()
    };
    format!("{base}{suffix}")
}

/// Add the credential, and the tags for the styles that carry them in the body.
fn shape_body(cfg: &Config, body: &[u8]) -> Vec<u8> {
    if cfg.style != Style::OpenAi || cfg.tags.is_empty() {
        return body.to_vec();
    }
    let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(body) else {
        return body.to_vec();
    };
    if value.get("tags").is_some() {
        return body.to_vec();
    }
    if let Some(object) = value.as_object_mut() {
        object.insert(
            "tags".to_string(),
            serde_json::Value::Array(
                cfg.tags
                    .iter()
                    .map(|t| serde_json::Value::String(t.clone()))
                    .collect(),
            ),
        );
        return value.to_string().into_bytes();
    }
    body.to_vec()
}

fn forward(
    cfg: &Config,
    method: &str,
    path: &str,
    body: &[u8],
) -> Result<(u16, String, Vec<u8>), String> {
    let url = upstream_url(&cfg.base, path);
    let shaped = shape_body(cfg, body);

    let mut request = match method {
        "GET" => ureq::get(&url),
        "POST" => ureq::post(&url),
        other => return Err(format!("unsupported method {other}")),
    }
    .timeout(cfg.timeout);

    request = match cfg.style {
        Style::OpenAi => request.set("Authorization", &format!("Bearer {}", cfg.key)),
        Style::Anthropic => request
            .set("x-api-key", &cfg.key)
            .set("anthropic-version", &cfg.anthropic_version),
    };
    if method == "POST" {
        request = request.set("content-type", "application/json");
    }

    let result = if method == "POST" {
        request.send_bytes(&shaped)
    } else {
        request.call()
    };

    match result {
        Ok(response) => {
            let status = response.status();
            let content_type = response
                .header("content-type")
                .unwrap_or("application/json")
                .to_string();
            let text = response
                .into_string()
                .map_err(|e| format!("reading the upstream reply: {e}"))?;
            Ok((status, content_type, text.into_bytes()))
        }
        Err(ureq::Error::Status(code, response)) => {
            // Pass the provider's own error through: the agent classifies it, and a 429
            // carries a Retry-After the agent honours. Retrying here would double the wait.
            let content_type = response
                .header("content-type")
                .unwrap_or("application/json")
                .to_string();
            let text = response.into_string().unwrap_or_default();
            Ok((code, content_type, text.into_bytes()))
        }
        Err(e) => Err(format!("{e}")),
    }
}

fn handle(mut stream: TcpStream, cfg: &Config) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(60)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(120)));

    let mut reader = match stream.try_clone() {
        Ok(clone) => BufReader::new(clone),
        Err(_) => return,
    };
    let request = match read_request(&mut reader) {
        Ok(r) => r,
        Err(e) => {
            let _ = respond(
                &mut stream,
                400,
                "application/json",
                &error_body(&format!("gateway: bad request: {e}")),
            );
            return;
        }
    };

    // The agent is told not to send credentials, but a reply that carried one must never
    // reach the provider twice or leak into an error message: drop them on the floor.
    let _ = request.header("authorization");

    let path = request.path.split('?').next().unwrap_or("/").to_string();
    let query = request
        .path
        .split_once('?')
        .map(|(_, q)| q.to_string())
        .unwrap_or_default();

    match (request.method.as_str(), path.as_str()) {
        ("GET", "/health") => {
            let body = serde_json::json!({ "ok": true, "style": cfg.style.as_str() })
                .to_string()
                .into_bytes();
            let _ = respond(&mut stream, 200, "application/json", &body);
        }
        ("POST", "/v1/chat/completions")
        | ("POST", "/v1/messages")
        | ("GET", "/v1/models") => {
            let full = if query.is_empty() {
                path.clone()
            } else {
                format!("{path}?{query}")
            };
            match forward(cfg, &request.method, &full, &request.body) {
                Ok((status, content_type, body)) => {
                    let _ = respond(&mut stream, status, &content_type, &body);
                }
                Err(e) => {
                    // No key, no upstream body: only what went wrong.
                    eprintln!("orbit-llm-gateway: {e}");
                    let _ = respond(
                        &mut stream,
                        502,
                        "application/json",
                        &error_body("gateway: the upstream provider is unreachable"),
                    );
                }
            }
        }
        (_, "/health") | (_, "/v1/chat/completions") | (_, "/v1/messages") | (_, "/v1/models") => {
            let _ = respond(
                &mut stream,
                405,
                "application/json",
                &error_body("gateway: method not allowed"),
            );
        }
        _ => {
            let _ = respond(
                &mut stream,
                404,
                "application/json",
                &error_body("gateway: no such path"),
            );
        }
    }
}

fn main() {
    let (cfg, listen) = match load_config() {
        Ok(v) => v,
        Err(e) => {
            eprintln!("orbit-llm-gateway: {e}");
            std::process::exit(2);
        }
    };
    let listener = match TcpListener::bind(&listen) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("orbit-llm-gateway: cannot listen on {listen}: {e}");
            std::process::exit(1);
        }
    };
    // The key is never printed, at any verbosity.
    println!(
        "orbit-llm-gateway: listening on {listen} -> {} ({})",
        cfg.base,
        cfg.style.as_str()
    );
    let _ = std::io::stdout().flush();

    // A one-shot deployment must be able to finish: the agent writes its done file when the
    // session ends, and the gateway leaves right after it.
    if let Some(path) = cfg.exit_file.clone() {
        std::thread::spawn(move || loop {
            if path.exists() {
                println!("orbit-llm-gateway: the session ended, exiting");
                let _ = std::io::stdout().flush();
                std::process::exit(0);
            }
            std::thread::sleep(Duration::from_millis(200));
        });
    }

    for incoming in listener.incoming() {
        match incoming {
            Ok(stream) => {
                let cfg = cfg.clone();
                std::thread::spawn(move || handle(stream, &cfg));
            }
            Err(e) => eprintln!("orbit-llm-gateway: accept failed: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(style: Style, tags: Vec<String>) -> Config {
        Config {
            key: "sk-test".to_string(),
            base: "https://example.invalid/v1".to_string(),
            style,
            tags,
            anthropic_version: "2023-06-01".to_string(),
            timeout: Duration::from_secs(5),
            exit_file: None,
        }
    }

    #[test]
    fn v1_prefix_is_replaced_by_the_provider_base() {
        assert_eq!(
            upstream_url("https://api.openai.com/v1", "/v1/chat/completions"),
            "https://api.openai.com/v1/chat/completions"
        );
        assert_eq!(
            upstream_url("https://api.example.com/v1", "/v1/models"),
            "https://api.example.com/v1/models"
        );
        // A path the agent sends without the prefix is forwarded as it is.
        assert_eq!(
            upstream_url("https://api.example.com/v1", "/healthz"),
            "https://api.example.com/v1/healthz"
        );
    }

    #[test]
    fn tags_are_added_for_openai_bodies() {
        let cfg = config(Style::OpenAi, vec!["user=abc".to_string()]);
        let body = br#"{"model":"m","messages":[]}"#;
        let shaped: serde_json::Value = serde_json::from_slice(&shape_body(&cfg, body)).unwrap();
        assert_eq!(shaped["tags"][0], "user=abc");
    }

    #[test]
    fn a_body_that_already_has_tags_is_left_alone() {
        let cfg = config(Style::OpenAi, vec!["user=abc".to_string()]);
        let body = br#"{"model":"m","tags":["keep"]}"#;
        let shaped: serde_json::Value = serde_json::from_slice(&shape_body(&cfg, body)).unwrap();
        assert_eq!(shaped["tags"][0], "keep");
    }

    #[test]
    fn anthropic_bodies_are_untouched() {
        let cfg = config(Style::Anthropic, vec!["user=abc".to_string()]);
        let body = br#"{"model":"m","messages":[]}"#;
        assert_eq!(shape_body(&cfg, body), body.to_vec());
    }

    #[test]
    fn a_non_json_body_is_forwarded_verbatim() {
        let cfg = config(Style::OpenAi, vec!["user=abc".to_string()]);
        assert_eq!(shape_body(&cfg, b"not json"), b"not json".to_vec());
    }
}
