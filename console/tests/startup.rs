//! Process-level tests: the fail-closed startup rule and one real end-to-end run.
//!
//! These spawn the actual `orbitd-console` binary, so they cover what unit tests cannot:
//! that a missing token is a non-zero exit *before* a listener exists, and that the printed
//! "listening on" line is a real address serving the real router.

mod common;

use std::io::{BufRead, BufReader};
use std::net::SocketAddr;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use common::{get, request, Fixture, TOKEN};
use serde_json::json;

const BINARY: &str = env!("CARGO_BIN_EXE_orbitd-console");

/// A child that is killed and reaped even when an assertion panics.
struct ChildGuard {
    child: Child,
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The bare invocation: no token, no listener, no UI override inherited from the caller's
/// shell — a developer with `ORBIT_CONSOLE_TOKEN` exported must still see the failure.
fn command() -> Command {
    let mut command = Command::new(BINARY);
    command
        .env_remove("ORBIT_CONSOLE_TOKEN")
        .env_remove("ORBIT_CONSOLE_LISTEN")
        .env_remove("ORBIT_UI_DIST")
        .env_remove("ORBIT_HUMAN_DIR")
        .env_remove("ORBIT_CONSOLE_AUTH")
        .env_remove("ORBIT_CONSOLE_TOKEN_USER")
        .env_remove("ORBIT_CONSOLE_USER_HEADER")
        .env_remove("ORBIT_CONSOLE_PROXY_SECRET")
        .env_remove("ORBIT_CONSOLE_PROXY_SECRET_HEADER")
        .env_remove("ORBIT_CONSOLE_ADMIN_USER")
        .env_remove("ORBIT_CONSOLE_JWT_SECRET")
        .env_remove("ORBIT_CONSOLE_JWT_JWKS_FILE")
        .env_remove("ORBIT_CONSOLE_JWT_ISSUER")
        .env_remove("ORBIT_CONSOLE_JWT_AUDIENCE")
        .env_remove("ORBIT_CONSOLE_ADMIN_ROLE")
        .env_remove("ORBIT_MAX_SESSIONS_PER_OWNER")
        .env_remove("ORBIT_MAX_SPEND_USD_PER_OWNER")
        .env_remove("ORBIT_RETENTION_DAYS")
        .env_remove("ORBIT_AUDIT_FILE")
        // A developer with a launcher configured in their shell must still get the default
        // read-only console: these tests assert the no-launcher behaviour.
        .env_remove("ORBIT_LAUNCHER")
        .env_remove("ORBIT_LAUNCHER_CMD")
        .env_remove("ORBIT_LAUNCHER_IMAGE")
        .env_remove("ORBIT_PROVIDER_KEY_FILE");
    command
}

#[test]
fn it_refuses_to_start_without_a_token_and_says_how_to_make_one() {
    let fixture = Fixture::new("startup-no-token");
    let output = command()
        .env("ORBIT_HOME", fixture.home())
        .output()
        .expect("run the console binary");

    assert!(
        !output.status.success(),
        "a console with no token must not start"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("ORBIT_CONSOLE_TOKEN"),
        "the failure must name the variable: {stderr}"
    );
    assert!(
        stderr.contains("openssl rand"),
        "the failure must say how to generate a token: {stderr}"
    );
    assert!(
        !String::from_utf8_lossy(&output.stdout).contains("listening"),
        "it must not announce a listener it refused to create"
    );
}

#[test]
fn a_blank_token_is_refused_too() {
    let fixture = Fixture::new("startup-blank-token");
    for blank in ["", "   "] {
        let output = command()
            .env("ORBIT_HOME", fixture.home())
            .env("ORBIT_CONSOLE_TOKEN", blank)
            .output()
            .expect("run the console binary");
        assert!(!output.status.success(), "a blank token must not start");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("ORBIT_CONSOLE_TOKEN"), "{stderr}");
        assert!(
            stderr.contains("empty") || stderr.contains("blank"),
            "the failure must explain that the token was blank: {stderr}"
        );
    }
}

#[test]
fn an_invalid_listen_address_is_refused_with_the_variable_named() {
    let fixture = Fixture::new("startup-listen");
    let output = command()
        .env("ORBIT_HOME", fixture.home())
        .env("ORBIT_CONSOLE_TOKEN", "a-real-token")
        // A hostname is not a socket address; the message must say what to write instead.
        .env("ORBIT_CONSOLE_LISTEN", "localhost:18991")
        .output()
        .expect("run the console binary");

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("ORBIT_CONSOLE_LISTEN"), "{stderr}");
}

#[test]
fn the_binary_serves_health_publicly_and_the_api_behind_the_token() {
    let fixture = Fixture::new("startup-e2e");
    fixture.write_session("demo", "");

    let mut child = command()
        .env("ORBIT_HOME", fixture.home())
        .env("ORBIT_CONSOLE_TOKEN", TOKEN)
        // Port 0: the kernel picks a free port and the binary prints the address it got.
        .env("ORBIT_CONSOLE_LISTEN", "127.0.0.1:0")
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn the console binary");
    let stdout = child.stdout.take().expect("the binary's stdout");
    let _guard = ChildGuard { child };

    // Read the announcement with a timeout, so a startup crash fails the test instead of
    // hanging it forever.
    let (sender, received) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut lines = BufReader::new(stdout).lines();
        if let Some(Ok(line)) = lines.next() {
            let _ = sender.send(line);
        }
        // Keep draining the pipe until the child exits. Closing our end early would make
        // the child's own startup printing fail with EPIPE, which has nothing to do with
        // what this test is about.
        for _ in lines {}
    });
    let line = received
        .recv_timeout(Duration::from_secs(20))
        .expect("the console never announced its address");
    let address = line
        .strip_prefix("orbitd-console listening on http://")
        .unwrap_or_else(|| panic!("unexpected first line: {line:?}"));
    let address: SocketAddr = address.parse().unwrap_or_else(|error| {
        panic!("the announced address {address:?} is not a socket address: {error}")
    });
    assert!(
        address.ip().is_loopback(),
        "the test asked for loopback and must not get {address}"
    );
    assert!(
        !line.contains(TOKEN),
        "the token must never be printed: {line:?}"
    );

    // The health probe is public.
    let response = get(address, "/api/health", None);
    assert_eq!(response.status, 200);
    assert_eq!(response.json(), json!({ "ok": true }));

    // The API is not.
    let response = get(address, "/api/sessions", None);
    assert_eq!(response.status, 401);

    // With the token, the real session the fixture wrote is visible.
    let response = get(address, "/api/sessions", Some(TOKEN));
    assert_eq!(response.status, 200);
    let sessions = response.json();
    assert_eq!(
        sessions,
        json!([{
            "session": "demo",
            "status": "running",
            "turns": 3,
            "cost_usd": 0.25,
            "task": "tidy the build",
            // Written by the fixture: a session with no launch record has no owner.
            "owner": null,
        }])
    );

    // The binary really serves the write path too.
    let response = common::post_json(
        address,
        "/api/sessions/demo/messages",
        Some(TOKEN),
        r#"{"text":"from the end-to-end test"}"#,
    );
    assert_eq!(response.status, 200);
    assert_eq!(
        std::fs::read_to_string(
            fixture
                .session_dir("demo")
                .join("human")
                .join("inbox.jsonl")
        )
        .expect("the human inbox was written"),
        "from the end-to-end test\n"
    );

    // An unknown API path is still authenticated before it is a 404.
    assert_eq!(request(address, "GET", "/api/nope", None, None).status, 401);
}
