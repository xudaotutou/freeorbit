//! Shared harness for the console's integration tests.
//!
//! Three pieces, none of which is the server under test:
//!
//! - [`Fixture`]: a throwaway `$LIMES_HOME` with a `sessions/` tree and (optionally) a
//!   `ui-dist/`, removed on drop.
//! - [`TestServer`]: the real router on a real TCP socket, on a kernel-assigned port. It is
//!   the same [`limes_console::router`] the binary serves, only wrapped in a shutdown
//!   channel so a test can stop it without leaking the listener.
//! - [`request`]: a hand-written HTTP/1.1 client over `std::net::TcpStream`.
//!
//! The client is hand-written on purpose. A high-level client normalizes `..` and `%2f` in
//! the path, and the traversal tests must deliver those bytes to the server exactly as an
//! attacker would. It also keeps the dependency list at zero.

#![allow(dead_code)]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use limes_console::config::{AuthSettings, LauncherSettings};
use limes_console::{AppState, Config};

static NEXT_FIXTURE: AtomicU64 = AtomicU64::new(0);

/// The token the harness server is started with. Fixed so the auth tests are explicit.
pub const TOKEN: &str = "test-token-2f8c1d7a";

/// A transcript with one of every event kind the session crate distinguishes.
pub const TRANSCRIPT: &str = r#"[
    {"role":"system","content":"you are an agent"},
    {"role":"user","content":"tidy the build"},
    {"role":"assistant","content":"{\"action\":\"exec\",\"shell\":\"make\"}"},
    {"role":"user","content":"\n[exit 0]\nbuild ok"},
    {"role":"user","content":"[human] use make -j4"},
    {"role":"user","content":"[turn 1 | 5 msgs | 3s]"}
]"#;

/// Two background tasks: one done, one cancelled.
pub const LEDGER: &str = r#"{"id":1,"event":"start","kind":"shell","at":"log/tasks/1.log"}
{"id":1,"event":"end","kind":"shell","at":"log/tasks/1.log","state":"done","exit":0,"output":""}
{"id":2,"event":"start","kind":"agent","at":"agents/agent-2"}
{"id":2,"event":"end","kind":"agent","at":"agents/agent-2","state":"cancelled"}
"#;

/// A throwaway `$LIMES_HOME`.
pub struct Fixture {
    root: PathBuf,
}

impl Fixture {
    pub fn new(tag: &str) -> Self {
        let unique = NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "limes-console-test-{}-{tag}-{unique}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("sessions")).expect("create fixture home");
        Self { root }
    }

    /// `$LIMES_HOME`: sessions live at `<home>/sessions/<id>`.
    pub fn home(&self) -> &Path {
        &self.root
    }

    pub fn sessions_root(&self) -> PathBuf {
        self.root.join("sessions")
    }

    /// Create `sessions/<id>` and return it.
    pub fn session_dir(&self, id: &str) -> PathBuf {
        let dir = self.sessions_root().join(id);
        std::fs::create_dir_all(&dir).expect("create session dir");
        dir
    }

    /// Write a file inside a session, creating parents.
    pub fn write(&self, id: &str, relative: &str, text: &str) {
        let path = self.session_dir(id).join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create parent");
        }
        std::fs::write(path, text).expect("write fixture file");
    }

    /// The standard session: `meta.json`, a full transcript and a task ledger.
    pub fn write_session(&self, id: &str, extra_meta: &str) {
        let meta = if extra_meta.trim().is_empty() {
            format!(
                r#"{{"session":"{id}","task":"tidy the build","turns":3,"cost_usd":0.25,"status":"running","started":"epoch:200"}}"#
            )
        } else {
            extra_meta.to_string()
        };
        self.write(id, "meta.json", &meta);
        self.write(id, "transcript.json", TRANSCRIPT);
        self.write(id, "log/tasks/index.jsonl", LEDGER);
    }

    /// A built UI: `index.html` and `app.js`, which is all `make ui` produces.
    pub fn write_ui_dist(&self) -> PathBuf {
        let dist = self.root.join("ui-dist");
        std::fs::create_dir_all(&dist).expect("create ui dist");
        std::fs::write(
            dist.join("index.html"),
            "<!DOCTYPE html><html><body><div id=\"app\"></div><script type=\"module\" src=\"app.js\"></script></body></html>",
        )
        .expect("write index");
        std::fs::write(
            dist.join("app.js"),
            "// the luna console module\nexport const ready = true;\n",
        )
        .expect("write app.js");
        dist
    }

    /// The default (absent) UI directory for this fixture.
    pub fn ui_dist(&self) -> PathBuf {
        self.root.join("ui-dist")
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// A configuration for a test server: this fixture's home, token mode, no launcher, no
/// quotas, no retention. Tests override the one field they exercise.
pub fn base_config(fixture: &Fixture) -> Config {
    Config {
        home: fixture.home().to_path_buf(),
        auth: AuthSettings::token_mode(TOKEN),
        listen: "127.0.0.1:0".parse().expect("a literal loopback address"),
        ui_dist: fixture.ui_dist(),
        launcher: LauncherSettings::default(),
        max_sessions_per_owner: 0,
        max_spend_usd_per_owner: 0.0,
        retention_days: 0,
        audit_file: fixture.home().join("audit").join("usage.jsonl"),
    }
}

/// The console router on an ephemeral port, with a real server thread behind it.
pub struct TestServer {
    pub addr: SocketAddr,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl TestServer {
    /// The usual server: the harness token, no UI build.
    pub fn start(fixture: &Fixture) -> Self {
        Self::start_with(fixture, TOKEN, None)
    }

    /// A server with a built UI to serve.
    pub fn start_with_ui(fixture: &Fixture) -> Self {
        let dist = fixture.write_ui_dist();
        Self::start_with(fixture, TOKEN, Some(dist))
    }

    pub fn start_with(fixture: &Fixture, token: &str, ui_dist: Option<PathBuf>) -> Self {
        Self::start_config(fixture, token, ui_dist, LauncherSettings::default())
    }

    /// A server with a caller-built configuration (auth mode, quotas, retention, launcher).
    ///
    /// The listen address is always an ephemeral loopback port: the caller builds everything
    /// else, so a multi-user test can say exactly which identity mode it exercises.
    pub fn start_with_config(_fixture: &Fixture, mut config: Config) -> Self {
        let std_listener =
            std::net::TcpListener::bind("127.0.0.1:0").expect("bind an ephemeral port");
        std_listener
            .set_nonblocking(true)
            .expect("put the listener in non-blocking mode");
        let addr = std_listener.local_addr().expect("listener address");
        config.listen = addr;
        Self::serve(config, std_listener, addr)
    }

    /// A server whose API may start sessions, with the given launcher settings.
    ///
    /// The `LocalLauncher` is pointed at whatever `LIMES_LAUNCHER_CMD` the settings name, so a
    /// test can hand it a fake runtime script without a container runtime being installed.
    pub fn start_with_launcher(fixture: &Fixture, launcher: LauncherSettings) -> Self {
        Self::start_config(fixture, TOKEN, None, launcher)
    }

    fn start_config(
        fixture: &Fixture,
        token: &str,
        ui_dist: Option<PathBuf>,
        launcher: LauncherSettings,
    ) -> Self {
        let std_listener =
            std::net::TcpListener::bind("127.0.0.1:0").expect("bind an ephemeral port");
        std_listener
            .set_nonblocking(true)
            .expect("put the listener in non-blocking mode");
        let addr = std_listener.local_addr().expect("listener address");
        let config = Config {
            auth: AuthSettings::token_mode(token),
            ui_dist: ui_dist.unwrap_or_else(|| fixture.ui_dist()),
            launcher,
            ..base_config(fixture)
        };
        Self::serve(config, std_listener, addr)
    }

    fn serve(mut config: Config, std_listener: std::net::TcpListener, addr: SocketAddr) -> Self {
        config.listen = addr;
        let state =
            Arc::new(AppState::new(config).expect("the test launcher configuration is valid"));
        let (shutdown, shutdown_rx) = tokio::sync::oneshot::channel();

        let thread = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build a test runtime");
            runtime.block_on(async move {
                let listener = tokio::net::TcpListener::from_std(std_listener)
                    .expect("hand the listener to tokio");
                let _ = limes_console::serve_with_shutdown(listener, state, async move {
                    let _ = shutdown_rx.await;
                })
                .await;
            });
        });

        Self {
            addr,
            shutdown: Some(shutdown),
            thread: Some(thread),
        }
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        // Stop the server before the fixture is removed, so the tests never race a listener
        // against `Fixture::drop`.
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// One parsed HTTP response.
#[derive(Debug)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl HttpResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        let name = name.to_ascii_lowercase();
        self.headers
            .iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| value.as_str())
    }

    pub fn json(&self) -> serde_json::Value {
        serde_json::from_str(&self.body)
            .unwrap_or_else(|error| panic!("body is not JSON ({error}): {}", self.body))
    }
}

pub fn get(addr: SocketAddr, path: &str, token: Option<&str>) -> HttpResponse {
    request(addr, "GET", path, token, None)
}

pub fn post(addr: SocketAddr, path: &str, token: Option<&str>) -> HttpResponse {
    request(addr, "POST", path, token, None)
}

pub fn post_json(addr: SocketAddr, path: &str, token: Option<&str>, body: &str) -> HttpResponse {
    request(addr, "POST", path, token, Some(body))
}

pub fn delete(addr: SocketAddr, path: &str, token: Option<&str>) -> HttpResponse {
    request(addr, "DELETE", path, token, None)
}

/// One hand-written HTTP/1.1 request. `path` goes on the wire exactly as given.
pub fn request(
    addr: SocketAddr,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<&str>,
) -> HttpResponse {
    request_with_headers(addr, method, path, token, body, &[])
}

/// The same request with extra headers, for the `header` identity mode.
pub fn request_with_headers(
    addr: SocketAddr,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<&str>,
    extra: &[(&str, &str)],
) -> HttpResponse {
    let mut stream = TcpStream::connect(addr).expect("connect to the test server");
    stream
        .set_read_timeout(Some(Duration::from_secs(15)))
        .expect("set a read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(15)))
        .expect("set a write timeout");

    let mut head =
        format!("{method} {path} HTTP/1.1\r\nHost: console.test\r\nConnection: close\r\n");
    if let Some(token) = token {
        head.push_str(&format!("Authorization: Bearer {token}\r\n"));
    }
    for (name, value) in extra {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    if let Some(body) = body {
        head.push_str("Content-Type: application/json\r\n");
        head.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    head.push_str("\r\n");

    let mut bytes = head.into_bytes();
    if let Some(body) = body {
        bytes.extend_from_slice(body.as_bytes());
    }
    stream.write_all(&bytes).expect("write the request");
    stream.flush().expect("flush the request");

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("read the response");
    parse(&raw)
}

fn parse(raw: &[u8]) -> HttpResponse {
    let split =
        find(raw, b"\r\n\r\n").unwrap_or_else(|| panic!("no header terminator in response"));
    let head = String::from_utf8_lossy(&raw[..split]).to_string();
    let mut body = raw[split + 4..].to_vec();

    let mut lines = head.split("\r\n");
    let status_line = lines.next().expect("status line");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or_else(|| panic!("bad status line: {status_line:?}"));

    let mut headers = Vec::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
        }
    }

    let chunked = headers.iter().any(|(name, value)| {
        name == "transfer-encoding" && value.to_ascii_lowercase().contains("chunked")
    });
    if chunked {
        body = dechunk(&body);
    }

    HttpResponse {
        status,
        headers,
        body: String::from_utf8_lossy(&body).to_string(),
    }
}

fn dechunk(mut rest: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let Some(end) = find(rest, b"\r\n") else {
            break;
        };
        let size_line = String::from_utf8_lossy(&rest[..end]).to_string();
        let size = usize::from_str_radix(size_line.split(';').next().unwrap_or("0").trim(), 16)
            .unwrap_or(0);
        rest = &rest[end + 2..];
        if size == 0 || rest.len() < size {
            break;
        }
        out.extend_from_slice(&rest[..size]);
        rest = &rest[size..];
        if rest.starts_with(b"\r\n") {
            rest = &rest[2..];
        }
    }
    out
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}
