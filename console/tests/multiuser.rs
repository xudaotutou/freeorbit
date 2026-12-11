//! The multi-user contract (P2-4): identity modes, ownership, quotas, retention, audit.
//!
//! Every test here drives the real router over a real socket, exactly like `tests/http.rs`,
//! but with a configuration that says *who is calling*: `token` (the single-user default),
//! `header` (a trusted loopback proxy) or `jwt` (an HS256 SSO token). The launcher is the same
//! fake `podman`/`kubectl` approach `tests/launcher.rs` uses, so starting a session exercises
//! the owner propagation without a container runtime or a cluster.
//!
//! What is pinned:
//!
//! - the three identity modes, including what each one refuses (a header off loopback, an
//!   expired or mis-signed JWT, a wrong proxy secret);
//! - ownership: another user's session answers **404**, not 403, and a session with no owner
//!   (the CLI's) is administrator-only and listed with `owner: null`;
//! - quotas: `ORBIT_MAX_SESSIONS_PER_OWNER` (409, with the limit and the count in the message)
//!   and `ORBIT_MAX_SPEND_USD_PER_OWNER` (403, read from the gateway's ledger, and only from
//!   lines that carry the optional `owner` field);
//! - attribution: `owner` in `launches.jsonl`, `<session>/owner`, and `ORBIT_LEDGER_OWNER` in
//!   the gateway's container args / Pod environment — never in the agent's;
//! - the console's own audit trail and the retention sweep (old `ephemeral/` copies go,
//!   `sessions/` stays).

mod common;

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use common::{base_config, get, post, request_with_headers, Fixture, TestServer, TOKEN};
use orbit_console::config::{AuthSettings, LauncherBackend, LauncherSettings};
use orbit_console::jwt::{base64url_encode, hmac_sha256};
use orbit_console::launcher::{read_launch, LAUNCHES_FILE, LEDGER_OWNER_VAR, OWNER_FILE};
use serde_json::json;

/// The HS256 secret the tests' "issuer" signs with. Long enough for the startup rule.
const JWT_SECRET: &str = "test-jwt-secret-0123456789abcdef0123456789";

/// A `Config` with this fixture's home and the given identity mode.
fn config_with_auth(fixture: &Fixture, auth: AuthSettings) -> orbit_console::Config {
    let mut config = base_config(fixture);
    config.auth = auth;
    config
}

/// A socket address for a header/JWT server: the harness always binds loopback.
fn serve(fixture: &Fixture, config: orbit_console::Config) -> TestServer {
    TestServer::start_with_config(fixture, config)
}

// --- identity helpers ---------------------------------------------------------------------

fn as_user(
    addr: std::net::SocketAddr,
    method: &str,
    path: &str,
    user: &str,
) -> common::HttpResponse {
    request_with_headers(
        addr,
        method,
        path,
        None,
        None,
        &[("X-Forwarded-User", user)],
    )
}

fn as_user_json(
    addr: std::net::SocketAddr,
    path: &str,
    user: &str,
    body: &str,
) -> common::HttpResponse {
    request_with_headers(
        addr,
        "POST",
        path,
        None,
        Some(body),
        &[("X-Forwarded-User", user)],
    )
}

/// Mint an HS256 token: the test suite plays the SSO issuer; the console only verifies.
fn token_for(subject: &str, roles: &[&str], expires_at: u64) -> String {
    let header = base64url_encode(br#"{"alg":"HS256","typ":"JWT"}"#);
    let payload = base64url_encode(
        serde_json::to_string(&json!({
            "sub": subject,
            "exp": expires_at,
            "roles": roles,
        }))
        .expect("serialize claims")
        .as_bytes(),
    );
    let signed = format!("{header}.{payload}");
    let signature = base64url_encode(&hmac_sha256(JWT_SECRET.as_bytes(), signed.as_bytes()));
    format!("{signed}.{signature}")
}

/// A token that is correctly shaped and signed with the wrong secret.
fn token_with_wrong_secret(subject: &str, expires_at: u64) -> String {
    let header = base64url_encode(br#"{"alg":"HS256","typ":"JWT"}"#);
    let payload = base64url_encode(
        serde_json::to_string(&json!({ "sub": subject, "exp": expires_at }))
            .unwrap()
            .as_bytes(),
    );
    let signed = format!("{header}.{payload}");
    let signature = base64url_encode(&hmac_sha256(
        b"not-the-configured-secret",
        signed.as_bytes(),
    ));
    format!("{signed}.{signature}")
}

/// A far-future expiry for "this token is valid now" tests.
fn later() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 3600
}

// --- fake container runtime ---------------------------------------------------------------

/// One recorded invocation of the fake `podman`.
#[derive(Debug, Clone)]
struct Invocation {
    args: Vec<String>,
}

impl Invocation {
    fn first(&self) -> &str {
        self.args.first().map(String::as_str).unwrap_or("")
    }

    fn has_arg(&self, needle: &str) -> bool {
        self.args.iter().any(|arg| arg == needle)
    }

    fn arg_index(&self, needle: &str) -> Option<usize> {
        self.args.iter().position(|arg| arg == needle)
    }
}

/// A fake container runtime: records argv, answers `run`/`rm`/`inspect`.
struct FakePodman {
    command: PathBuf,
    log: PathBuf,
    state: PathBuf,
    key_file: PathBuf,
}

impl FakePodman {
    fn install(fixture: &Fixture) -> Self {
        let root = fixture.home().join("fake-podman");
        let bin = root.join("bin");
        let state = root.join("state");
        std::fs::create_dir_all(&bin).expect("create fake bin dir");
        std::fs::create_dir_all(&state).expect("create fake state dir");
        let log = root.join("invocations.log");
        let command = bin.join("podman");
        let key_file = fixture.home().join("provider.key");
        let script = format!(
            r#"#!/bin/sh
log='{log}'
state='{state}'
{{
  printf 'INVOCATION\n'
  for arg in "$@"; do printf 'ARG %s\n' "$arg"; done
  printf 'END\n'
}} >> "$log"
case "${{1:-}}" in
  run) exit 0 ;;
  rm) exit 0 ;;
  inspect)
    case "$*" in
      *ExitCode*) printf '1\n'; exit 0 ;;
    esac
    if [ -f "$state/running" ]; then printf 'true\n'; else printf 'false\n'; fi
    exit 0 ;;
  *) exit 0 ;;
esac
"#,
            log = log.display(),
            state = state.display(),
        );
        std::fs::write(&command, script).expect("write the fake podman script");
        make_executable(&command);
        Self {
            command,
            log,
            state,
            key_file,
        }
    }

    fn write_key(&self) -> &'static str {
        std::fs::write(&self.key_file, "sk-multiuser-test-key-4f2b\n").expect("write fake key");
        "sk-multiuser-test-key-4f2b"
    }

    fn settings(&self) -> LauncherSettings {
        LauncherSettings {
            backend: LauncherBackend::Local,
            command: self.command.display().to_string(),
            image: "freeorbit:test".to_string(),
            provider_key_file: Some(self.key_file.clone()),
            ..LauncherSettings::default()
        }
    }

    fn set_running(&self, running: bool) {
        let marker = self.state.join("running");
        if running {
            std::fs::write(&marker, "").unwrap();
        } else {
            let _ = std::fs::remove_file(marker);
        }
    }

    fn invocations(&self) -> Vec<Invocation> {
        let Ok(text) = std::fs::read_to_string(&self.log) else {
            return Vec::new();
        };
        let mut calls = Vec::new();
        let mut current: Option<Invocation> = None;
        for line in text.lines() {
            if line == "INVOCATION" {
                current = Some(Invocation { args: Vec::new() });
            } else if line == "END" {
                if let Some(call) = current.take() {
                    calls.push(call);
                }
            } else if let (Some(call), Some(arg)) = (current.as_mut(), line.strip_prefix("ARG ")) {
                call.args.push(arg.to_string());
            }
        }
        calls
    }

    fn runs(&self) -> Vec<Invocation> {
        self.invocations()
            .into_iter()
            .filter(|call| call.first() == "run")
            .collect()
    }
}

/// A fake `kubectl`: records argv and stdin, answers `create`/`get`/`delete`.
struct FakeKubectl {
    command: PathBuf,
    state: PathBuf,
}

impl FakeKubectl {
    fn install(fixture: &Fixture) -> Self {
        let root = fixture.home().join("fake-kubectl");
        let bin = root.join("bin");
        let state = root.join("state");
        std::fs::create_dir_all(&bin).expect("create fake kubectl bin");
        std::fs::create_dir_all(&state).expect("create fake kubectl state");
        let command = bin.join("kubectl");
        let script = format!(
            r#"#!/bin/sh
state='{state}'
n=0
if [ -f "$state/count" ]; then n=$(cat "$state/count"); fi
n=$((n + 1))
printf '%s\n' "$n" > "$state/count"
{{
  printf 'INVOCATION %s\n' "$n"
  for arg in "$@"; do printf 'ARG %s\n' "$arg"; done
  printf 'END\n'
}} >> "$state/log"
cat > "$state/stdin.$n"
sub=
for arg in "$@"; do
  case "$arg" in create|get|delete) sub=$arg; break ;; esac
done
case "$sub" in
  create) printf 'pod/freeorbit-created\n'; exit 0 ;;
  get)
    if [ -f "$state/pod.json" ]; then cat "$state/pod.json"; exit 0; fi
    printf 'Error from server (NotFound): pods "x" not found\n' >&2; exit 1 ;;
  delete) printf 'pod deleted\n'; exit 0 ;;
  *) exit 0 ;;
esac
"#,
            state = state.display(),
        );
        std::fs::write(&command, script).expect("write the fake kubectl script");
        make_executable(&command);
        Self { command, state }
    }

    fn settings(&self) -> LauncherSettings {
        LauncherSettings {
            backend: LauncherBackend::K8s,
            command: self.command.display().to_string(),
            image: "freeorbit:test".to_string(),
            key_secret: Some("freeorbit-credentials".to_string()),
            namespace: Some("freeorbit".to_string()),
            ..LauncherSettings::default()
        }
    }

    /// The Pod manifest the single `create` call received.
    fn manifest(&self) -> serde_json::Value {
        let log = std::fs::read_to_string(self.state.join("log")).expect("kubectl log");
        let number = log
            .lines()
            .filter(|line| line.starts_with("INVOCATION "))
            .find_map(|line| {
                // The manifest is the one stdin whose JSON is a Pod.
                let number = line.strip_prefix("INVOCATION ")?.trim().to_string();
                let text =
                    std::fs::read_to_string(self.state.join(format!("stdin.{number}"))).ok()?;
                serde_json::from_str::<serde_json::Value>(&text)
                    .ok()
                    .filter(|value| value["kind"] == json!("Pod"))
                    .map(|_| number)
            })
            .expect("one kubectl create with a Pod manifest");
        let text = std::fs::read_to_string(self.state.join(format!("stdin.{number}"))).unwrap();
        serde_json::from_str(&text).expect("the manifest is JSON")
    }
}

#[cfg(unix)]
fn make_executable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
        .expect("make the fake executable");
}

#[cfg(not(unix))]
fn make_executable(_path: &Path) {}

// --- small helpers ------------------------------------------------------------------------

/// The session id in a 201 body.
fn session_id(response: &common::HttpResponse) -> String {
    response.json()["session"]
        .as_str()
        .unwrap_or_else(|| panic!("no session id in {}", response.body))
        .to_string()
}

/// A config with a local launcher (fake podman) and the given identity mode.
fn launcher_config(
    fixture: &Fixture,
    fake: &FakePodman,
    auth: AuthSettings,
) -> orbit_console::Config {
    fake.write_key();
    let mut config = config_with_auth(fixture, auth);
    config.launcher = fake.settings();
    config
}

/// Run the console binary with an environment that makes one configuration point.
fn run_binary(fixture: &Fixture, env: &[(&str, &str)]) -> std::process::Output {
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_orbitd-console"));
    // Hermetic: a developer's shell must not change what this test configures.
    for name in [
        "ORBIT_CONSOLE_AUTH",
        "ORBIT_CONSOLE_TOKEN",
        "ORBIT_CONSOLE_LISTEN",
        "ORBIT_CONSOLE_TOKEN_USER",
        "ORBIT_CONSOLE_USER_HEADER",
        "ORBIT_CONSOLE_PROXY_SECRET",
        "ORBIT_CONSOLE_JWT_SECRET",
        "ORBIT_CONSOLE_JWT_JWKS_FILE",
        "ORBIT_RETENTION_DAYS",
        "ORBIT_AUDIT_FILE",
        "ORBIT_LAUNCHER",
    ] {
        command.env_remove(name);
    }
    command.env("ORBIT_HOME", fixture.home());
    for (name, value) in env {
        command.env(name, value);
    }
    command.output().expect("run the console binary")
}

// =========================================================================================
// 1. token mode: unchanged single-user behaviour
// =========================================================================================

#[test]
fn token_mode_keeps_the_single_user_administrator_behaviour() {
    let fixture = Fixture::new("mu-token");
    fixture.write_session("cli-session", "");
    let server = TestServer::start(&fixture);

    // No token, wrong token: the same 401 as before multi-user existed.
    let response = get(server.addr, "/api/sessions", None);
    assert_eq!(response.status, 401);
    assert_eq!(
        response.json()["error"],
        json!("missing or invalid bearer token")
    );
    assert_eq!(response.header("www-authenticate"), Some("Bearer"));
    assert_eq!(get(server.addr, "/api/sessions", Some("wrong")).status, 401);

    // The one token is the single administrator, so it sees the CLI session (owner: null).
    let response = get(server.addr, "/api/sessions", Some(TOKEN));
    assert_eq!(response.status, 200);
    assert_eq!(response.json()[0]["session"], json!("cli-session"));
    assert_eq!(response.json()[0]["owner"], json!(null));

    // Administrator-only endpoints are open to the single-user identity.
    assert_eq!(get(server.addr, "/api/retention", Some(TOKEN)).status, 200);
}

// =========================================================================================
// 2. header mode
// =========================================================================================

#[test]
fn header_mode_takes_the_user_from_the_forwarded_header() {
    let fixture = Fixture::new("mu-header");
    let auth = AuthSettings::header_mode("X-Forwarded-User");
    let server = serve(&fixture, config_with_auth(&fixture, auth));

    // Without the header there is no identity: 401 and a message naming the header.
    let response = get(server.addr, "/api/sessions", None);
    assert_eq!(response.status, 401);
    assert!(
        response.json()["error"]
            .as_str()
            .unwrap_or("")
            .contains("X-Forwarded-User"),
        "the 401 names the header: {}",
        response.body
    );

    // With it, the caller is that user: a fresh home means they see nothing of their own.
    let response = as_user(server.addr, "GET", "/api/sessions", "alice");
    assert_eq!(response.status, 200, "body: {}", response.body);
    assert_eq!(response.json(), json!([]));

    // A different header value is a different identity, not a different token.
    assert_eq!(
        as_user(server.addr, "GET", "/api/sessions", "bob").status,
        200
    );

    // The shell stays public; the API does not.
    assert_eq!(get(server.addr, "/api/health", None).status, 200);
}

#[test]
fn header_mode_refuses_a_non_loopback_listener() {
    // The rule is enforced at configuration time, so both the library and the binary refuse.
    let error = orbit_console::Config::from_source(
        |name| match name {
            "ORBIT_CONSOLE_AUTH" => Some("header".to_string()),
            "ORBIT_CONSOLE_LISTEN" => Some("0.0.0.0:18991".to_string()),
            _ => None,
        },
        None,
    )
    .err()
    .expect("header mode on a reachable socket must not start")
    .to_string();
    assert!(error.contains("loopback"), "{error}");
    assert!(error.contains("trusting a header"), "{error}");

    // The real binary exits non-zero before it binds, and says why.
    let fixture = Fixture::new("mu-header-listen");
    let output = run_binary(
        &fixture,
        &[
            ("ORBIT_CONSOLE_AUTH", "header"),
            ("ORBIT_CONSOLE_LISTEN", "0.0.0.0:0"),
        ],
    );
    assert!(!output.status.success(), "it must not start");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("loopback"), "{stderr}");
    assert!(
        !String::from_utf8_lossy(&output.stdout).contains("listening"),
        "it must not announce a listener it refused to create"
    );
}

#[test]
fn header_mode_checks_the_proxy_secret_when_one_is_configured() {
    let fixture = Fixture::new("mu-proxy-secret");
    let auth = AuthSettings::header_mode_with(
        "X-Forwarded-User",
        Some("edge-secret".to_string()),
        "X-Proxy-Secret",
        None,
    );
    let server = serve(&fixture, config_with_auth(&fixture, auth));

    // A user header without the proxy secret is refused: a local process that is not the
    // proxy cannot become a user.
    assert_eq!(
        as_user(server.addr, "GET", "/api/sessions", "alice").status,
        401
    );

    let request = |secret: &str| {
        request_with_headers(
            server.addr,
            "GET",
            "/api/sessions",
            None,
            None,
            &[("X-Forwarded-User", "alice"), ("X-Proxy-Secret", secret)],
        )
    };
    assert_eq!(request("wrong").status, 401);
    let response = request("edge-secret");
    assert_eq!(response.status, 200, "body: {}", response.body);
}

// =========================================================================================
// 3. JWT mode (HS256)
// =========================================================================================

#[test]
fn jwt_mode_verifies_hs256_and_maps_the_subject() {
    let fixture = Fixture::new("mu-jwt");
    let server = serve(
        &fixture,
        config_with_auth(&fixture, AuthSettings::jwt_hs256(JWT_SECRET)),
    );

    let valid = token_for("alice", &[], later());
    let response = get(server.addr, "/api/sessions", Some(&valid));
    assert_eq!(response.status, 200, "body: {}", response.body);
    assert_eq!(response.json(), json!([]));

    // Expired, mis-signed, alg:none and missing are all 401.
    let expired = token_for("alice", &[], 1000);
    assert_eq!(
        get(server.addr, "/api/sessions", Some(&expired)).status,
        401
    );

    let wrong = token_with_wrong_secret("alice", later());
    assert_eq!(get(server.addr, "/api/sessions", Some(&wrong)).status, 401);

    let header = base64url_encode(br#"{"alg":"none"}"#);
    let payload = base64url_encode(
        serde_json::to_string(&json!({ "sub": "alice", "exp": later() }))
            .unwrap()
            .as_bytes(),
    );
    let none = format!("{header}.{payload}.c2ln");
    assert_eq!(get(server.addr, "/api/sessions", Some(&none)).status, 401);

    assert_eq!(get(server.addr, "/api/sessions", None).status, 401);
}

#[test]
fn jwt_roles_decide_who_is_an_administrator() {
    let fixture = Fixture::new("mu-jwt-admin");
    fixture.write_session("cli-session", "");
    let config = config_with_auth(&fixture, AuthSettings::jwt_hs256(JWT_SECRET));
    let server = serve(&fixture, config);

    // A plain user does not see a session with no owner; an admin does, marked null.
    let reader = token_for("alice", &["reader"], later());
    let response = get(server.addr, "/api/sessions", Some(&reader));
    assert_eq!(response.status, 200);
    assert_eq!(response.json(), json!([]));

    let admin = token_for("root", &["reader", "admin"], later());
    let response = get(server.addr, "/api/sessions", Some(&admin));
    assert_eq!(response.status, 200);
    assert_eq!(response.json()[0]["session"], json!("cli-session"));
    assert_eq!(response.json()[0]["owner"], json!(null));

    // Only the admin may use the retention report.
    assert_eq!(
        get(server.addr, "/api/retention", Some(&reader)).status,
        403
    );
    assert_eq!(get(server.addr, "/api/retention", Some(&admin)).status, 200);
}

// =========================================================================================
// 4. ownership
// =========================================================================================

#[test]
fn another_users_session_is_invisible_not_forbidden() {
    let fixture = Fixture::new("mu-ownership");
    let fake = FakePodman::install(&fixture);
    let auth = AuthSettings::header_mode("X-Forwarded-User");
    let server = serve(&fixture, launcher_config(&fixture, &fake, auth));

    // Alice starts a session.
    let response = as_user_json(
        server.addr,
        "/api/sessions",
        "alice",
        r#"{"task":"alice's build"}"#,
    );
    assert_eq!(response.status, 201, "body: {}", response.body);
    let id = session_id(&response);
    // The fake agent does not run, so it never writes the session record the list reads.
    fixture.write_session(&id, "");

    // Alice sees it; the owner is recorded.
    let response = as_user(server.addr, "GET", "/api/sessions", "alice");
    assert_eq!(response.json()[0]["session"], json!(id));
    assert_eq!(response.json()[0]["owner"], json!("alice"));
    assert_eq!(
        as_user(server.addr, "GET", &format!("/api/sessions/{id}"), "alice").status,
        200
    );

    // Bob sees nothing in the list, and every session-scoped endpoint answers exactly like a
    // nonexistent id: 404, never 403 (an existence oracle).
    assert_eq!(
        as_user(server.addr, "GET", "/api/sessions", "bob").json(),
        json!([])
    );
    for (method, path) in [
        ("GET", format!("/api/sessions/{id}")),
        ("GET", format!("/api/sessions/{id}/events")),
        ("POST", format!("/api/sessions/{id}/messages")),
        ("POST", format!("/api/sessions/{id}/stop")),
        ("DELETE", format!("/api/sessions/{id}")),
    ] {
        let response = if method == "POST" && path.ends_with("/messages") {
            as_user_json(server.addr, &path, "bob", r#"{"text":"hello"}"#)
        } else {
            as_user(server.addr, method, &path, "bob")
        };
        assert_eq!(
            response.status, 404,
            "{method} {path} as bob must be a 404, got {} {}",
            response.status, response.body
        );
        assert_eq!(
            response.json()["error"],
            json!(format!("no session with id {id:?}")),
            "the refusal is byte-identical to a nonexistent id"
        );
    }

    // Nothing bob did wrote to the session's inbox or left a stop request.
    assert!(!fixture.session_dir(&id).join("stop").exists());
    assert!(!fixture
        .session_dir(&id)
        .join("human")
        .join("inbox.jsonl")
        .exists());
}

#[test]
fn a_session_with_no_owner_is_administrator_only() {
    let fixture = Fixture::new("mu-no-owner");
    // Started by the CLI: no launch record, so no owner. Same for a record from before
    // multi-user existed.
    fixture.write_session("cli-session", "");

    // Administrator (token mode) sees it, with `owner: null`.
    let admin = TestServer::start(&fixture);
    let response = get(admin.addr, "/api/sessions", Some(TOKEN));
    assert_eq!(response.status, 200);
    assert_eq!(response.json()[0]["owner"], json!(null));
    assert_eq!(
        get(admin.addr, "/api/sessions/cli-session", Some(TOKEN)).status,
        200
    );
    drop(admin);

    // A regular header-mode user does not, and its detail is a 404.
    let auth = AuthSettings::header_mode("X-Forwarded-User");
    let server = serve(&fixture, config_with_auth(&fixture, auth));
    assert_eq!(
        as_user(server.addr, "GET", "/api/sessions", "alice").json(),
        json!([])
    );
    assert_eq!(
        as_user(server.addr, "GET", "/api/sessions/cli-session", "alice").status,
        404
    );
}

// =========================================================================================
// 5. quotas
// =========================================================================================

#[test]
fn the_session_quota_returns_409_with_the_limit_and_the_current_count() {
    let fixture = Fixture::new("mu-session-quota");
    let fake = FakePodman::install(&fixture);
    let auth = AuthSettings::header_mode("X-Forwarded-User");
    let mut config = launcher_config(&fixture, &fake, auth);
    config.max_sessions_per_owner = 1;
    let server = serve(&fixture, config);

    // The fake runtime reports the first session as running.
    let response = as_user_json(server.addr, "/api/sessions", "alice", r#"{"task":"first"}"#);
    assert_eq!(response.status, 201, "body: {}", response.body);
    fake.set_running(true);

    let response = as_user_json(
        server.addr,
        "/api/sessions",
        "alice",
        r#"{"task":"second"}"#,
    );
    assert_eq!(response.status, 409, "body: {}", response.body);
    let error = response.json()["error"].as_str().unwrap_or("").to_string();
    assert!(
        error.contains("limit 1"),
        "the message states the limit: {error}"
    );
    assert!(
        error.contains("1 active"),
        "the message states the current count: {error}"
    );
    assert!(
        error.contains("ORBIT_MAX_SESSIONS_PER_OWNER"),
        "the message names the variable: {error}"
    );
    assert_eq!(fake.runs().len(), 2, "the refused start ran nothing");

    // Once the backend reports the session as finished, the slot is free.
    fake.set_running(false);
    let response = as_user_json(server.addr, "/api/sessions", "alice", r#"{"task":"third"}"#);
    assert_eq!(response.status, 201, "body: {}", response.body);

    // Another user has their own quota.
    fake.set_running(true);
    let response = as_user_json(
        server.addr,
        "/api/sessions",
        "bob",
        r#"{"task":"bob's build"}"#,
    );
    assert_eq!(response.status, 201, "body: {}", response.body);
}

#[test]
fn the_spend_quota_reads_only_attributed_ledger_lines() {
    let fixture = Fixture::new("mu-spend-quota");
    let fake = FakePodman::install(&fixture);
    let auth = AuthSettings::header_mode("X-Forwarded-User");
    let mut config = launcher_config(&fixture, &fake, auth);
    config.max_spend_usd_per_owner = 1.0;

    // The gateway's ledger: two lines attributed to alice ($2.00 total), one unattributed
    // ($100 — skipped, because the owner field is optional), one for bob.
    let audit = fixture.home().join("audit");
    std::fs::create_dir_all(&audit).unwrap();
    std::fs::write(
        audit.join("usage.jsonl"),
        concat!(
            r#"{"ts":1,"model":"m","cost_usd":1.5,"owner":"alice"}"#,
            "\n",
            r#"{"ts":2,"model":"m","cost_usd":0.5,"owner":"alice"}"#,
            "\n",
            r#"{"ts":3,"model":"m","cost_usd":100.0}"#,
            "\n",
            r#"{"ts":4,"model":"m","cost_usd":0.25,"owner":"bob"}"#,
            "\n",
        ),
    )
    .unwrap();
    let server = serve(&fixture, config);

    let response = as_user_json(
        server.addr,
        "/api/sessions",
        "alice",
        r#"{"task":"over budget"}"#,
    );
    assert_eq!(response.status, 403, "body: {}", response.body);
    let error = response.json()["error"].as_str().unwrap_or("").to_string();
    assert!(
        error.contains("$2.00"),
        "it reports the spend it used: {error}"
    );
    assert!(error.contains("$1.00"), "it reports the limit: {error}");
    assert!(
        error.contains("owner"),
        "it explains the attribution rule: {error}"
    );
    assert!(fake.runs().is_empty(), "the refused start ran nothing");

    // Bob is under the limit, and the unattributed $100 is not charged to anybody.
    let response = as_user_json(
        server.addr,
        "/api/sessions",
        "bob",
        r#"{"task":"within budget"}"#,
    );
    assert_eq!(response.status, 201, "body: {}", response.body);
}

// =========================================================================================
// 6. attribution: launches.jsonl, owner file, ORBIT_LEDGER_OWNER
// =========================================================================================

#[test]
fn the_launch_record_and_owner_file_name_the_owner() {
    let fixture = Fixture::new("mu-record");
    let fake = FakePodman::install(&fixture);
    let auth = AuthSettings::header_mode("X-Forwarded-User");
    let server = serve(&fixture, launcher_config(&fixture, &fake, auth));

    let response = as_user_json(
        server.addr,
        "/api/sessions",
        "alice",
        r#"{"task":"tidy the build"}"#,
    );
    assert_eq!(response.status, 201, "body: {}", response.body);
    let id = session_id(&response);

    // The authoritative record: an `owner` field in the append-only launch record.
    let record = read_launch(fixture.home(), &id)
        .expect("launches.jsonl is readable")
        .expect("the launch was recorded");
    assert_eq!(record.owner.as_deref(), Some("alice"));
    let text = std::fs::read_to_string(fixture.home().join(LAUNCHES_FILE)).unwrap();
    assert!(
        text.contains(r#""owner":"alice""#),
        "the documented field is written: {text}"
    );

    // The convenience copy in the session directory: one line, never a secret.
    assert_eq!(
        std::fs::read_to_string(fixture.session_dir(&id).join(OWNER_FILE)).unwrap(),
        "alice\n"
    );
}

#[test]
fn the_local_gateways_argv_carries_the_ledger_owner_and_the_agents_does_not() {
    let fixture = Fixture::new("mu-ledger-local");
    let fake = FakePodman::install(&fixture);
    let auth = AuthSettings::header_mode("X-Forwarded-User");
    let server = serve(&fixture, launcher_config(&fixture, &fake, auth));

    let response = as_user_json(
        server.addr,
        "/api/sessions",
        "alice",
        r#"{"task":"tidy the build"}"#,
    );
    assert_eq!(response.status, 201, "body: {}", response.body);
    let id = session_id(&response);

    let runs = fake.runs();
    assert_eq!(runs.len(), 2, "agent then gateway: {runs:?}");
    let (agent, gateway) = (&runs[0], &runs[1]);
    assert!(
        gateway.has_arg(&format!("{LEDGER_OWNER_VAR}=alice")),
        "the gateway is told who the ledger line belongs to: {:?}",
        gateway.args
    );
    assert!(
        !agent.has_arg(&format!("{LEDGER_OWNER_VAR}=alice"))
            && !agent.args.iter().any(|arg| arg.contains(LEDGER_OWNER_VAR)),
        "the agent never receives attribution: {:?}",
        agent.args
    );
    assert!(
        gateway.arg_index("--name").is_some(),
        "the gateway invocation is the second container: {:?}",
        gateway.args
    );
    let _ = id;
}

#[test]
fn the_kubernetes_gateway_environment_carries_the_ledger_owner() {
    let fixture = Fixture::new("mu-ledger-k8s");
    let fake = FakeKubectl::install(&fixture);
    let auth = AuthSettings::header_mode("X-Forwarded-User");
    let mut config = config_with_auth(&fixture, auth);
    config.launcher = fake.settings();
    let server = TestServer::start_with_config(&fixture, config);

    let response = as_user_json(
        server.addr,
        "/api/sessions",
        "alice",
        r#"{"task":"tidy the build"}"#,
    );
    assert_eq!(response.status, 201, "body: {}", response.body);

    let manifest = fake.manifest();
    let containers = manifest["spec"]["containers"]
        .as_array()
        .expect("containers");
    let gateway = containers
        .iter()
        .find(|container| container["name"] == json!("gateway"))
        .expect("a gateway container");
    let agent = containers
        .iter()
        .find(|container| container["name"] == json!("agent"))
        .expect("an agent container");
    let env_of = |container: &serde_json::Value, name: &str| {
        container["env"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|entry| entry["name"] == json!(name))
            .and_then(|entry| entry["value"].as_str())
            .map(str::to_string)
    };
    assert_eq!(
        env_of(gateway, LEDGER_OWNER_VAR).as_deref(),
        Some("alice"),
        "the Pod's gateway container gets the owner"
    );
    assert_eq!(
        env_of(agent, LEDGER_OWNER_VAR),
        None,
        "the agent container never gets the owner"
    );
}

// =========================================================================================
// 7. the console's own audit trail
// =========================================================================================

#[test]
fn the_console_audit_records_every_control_action() {
    let fixture = Fixture::new("mu-audit");
    let fake = FakePodman::install(&fixture);
    let auth = AuthSettings::header_mode("X-Forwarded-User");
    let server = serve(&fixture, launcher_config(&fixture, &fake, auth));

    let response = as_user_json(
        server.addr,
        "/api/sessions",
        "alice",
        r#"{"task":"tidy the build"}"#,
    );
    assert_eq!(response.status, 201, "body: {}", response.body);
    let id = session_id(&response);
    assert_eq!(
        as_user_json(
            server.addr,
            &format!("/api/sessions/{id}/messages"),
            "alice",
            r#"{"text":"please run the tests"}"#,
        )
        .status,
        200
    );
    assert_eq!(
        as_user(
            server.addr,
            "POST",
            &format!("/api/sessions/{id}/stop"),
            "alice"
        )
        .status,
        200
    );
    assert_eq!(
        as_user(
            server.addr,
            "DELETE",
            &format!("/api/sessions/{id}"),
            "alice"
        )
        .status,
        200
    );

    let text = std::fs::read_to_string(fixture.home().join("console-audit.jsonl"))
        .expect("the console wrote its audit trail");
    let entries: Vec<serde_json::Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).expect("one JSON object per line"))
        .collect();
    let actions: Vec<&str> = entries
        .iter()
        .map(|entry| entry["action"].as_str().expect("action"))
        .collect();
    assert_eq!(
        actions,
        ["launch", "message", "stop", "stop"],
        "every write action is one line: {text}"
    );
    for entry in &entries {
        assert_eq!(entry["user"], json!("alice"));
        assert_eq!(entry["session"], json!(id));
        assert_eq!(entry["ok"], json!(true));
        assert!(entry["ts"].as_u64().unwrap_or(0) > 0);
    }
}

// =========================================================================================
// 8. retention
// =========================================================================================

/// Make a whole tree look `days` days old (files, directories, and the root itself).
fn age_tree(root: &Path, days: u64) {
    let when = SystemTime::now() - Duration::from_secs(days * 24 * 60 * 60);
    let times = std::fs::FileTimes::new().set_modified(when);
    let mut paths = vec![root.to_path_buf()];
    let mut index = 0;
    while index < paths.len() {
        let path = paths[index].clone();
        index += 1;
        if path.is_dir() {
            for entry in std::fs::read_dir(&path).unwrap().flatten() {
                paths.push(entry.path());
            }
        }
    }
    // Files first, directories last: writing a file updates its parent's mtime.
    for path in paths.iter().rev() {
        std::fs::File::open(path)
            .unwrap()
            .set_times(times)
            .unwrap_or_else(|error| panic!("could not age {}: {error}", path.display()));
    }
}

#[test]
fn retention_prunes_old_workspace_copies_and_never_session_records() {
    let fixture = Fixture::new("mu-retention");
    let mut config = base_config(&fixture);
    config.retention_days = 30;

    // A disposable workspace copy, 60 days old, and a session record of the same name.
    let ephemeral = fixture
        .home()
        .join("ephemeral")
        .join("old-run")
        .join("work");
    std::fs::create_dir_all(&ephemeral).unwrap();
    std::fs::write(ephemeral.join("seed.txt"), "copy").unwrap();
    age_tree(&fixture.home().join("ephemeral/old-run"), 60);
    fixture.write_session("old-run", "");

    // A young copy must survive.
    let young = fixture
        .home()
        .join("ephemeral")
        .join("young-run")
        .join("work");
    std::fs::create_dir_all(&young).unwrap();
    std::fs::write(young.join("seed.txt"), "copy").unwrap();

    // The report and the sweep are administrator-only: token mode is the single-user
    // administrator; header mode is a regular user.
    let server = serve(
        &fixture,
        config_with_auth(&fixture, AuthSettings::header_mode("X-Forwarded-User")),
    );
    let mut admin_config = base_config(&fixture);
    admin_config.retention_days = 30;
    let admin = TestServer::start_with_config(&fixture, admin_config);

    assert_eq!(
        as_user(server.addr, "GET", "/api/retention", "alice").status,
        403
    );
    assert_eq!(
        as_user(server.addr, "POST", "/api/retention/prune", "alice").status,
        403
    );

    let response = get(admin.addr, "/api/retention", Some(TOKEN));
    assert_eq!(response.status, 200, "body: {}", response.body);
    let report = response.json();
    assert_eq!(report["days"], json!(30));
    assert_eq!(report["enabled"], json!(true));
    let candidates = report["candidates"].as_array().expect("candidates");
    assert_eq!(candidates.len(), 1, "only the 60-day copy: {report}");
    assert_eq!(candidates[0]["session"], json!("old-run"));
    assert_eq!(candidates[0]["path"], json!("ephemeral/old-run"));

    let response = post(admin.addr, "/api/retention/prune", Some(TOKEN));
    assert_eq!(response.status, 200, "body: {}", response.body);
    assert_eq!(response.json()["removed"], json!(["old-run"]));

    assert!(
        !fixture.home().join("ephemeral/old-run").exists(),
        "the old workspace copy is gone"
    );
    assert!(
        fixture.home().join("ephemeral/young-run").exists(),
        "a young copy survives"
    );
    assert!(
        fixture.session_dir("old-run").join("meta.json").exists(),
        "the session record is never pruned"
    );
    assert!(
        fixture
            .session_dir("old-run")
            .join("transcript.json")
            .exists(),
        "the transcript is never pruned"
    );
    drop(admin);
    drop(server);
}

// =========================================================================================
// 9. the explicit-id adoption rule
// =========================================================================================

#[test]
fn a_supplied_session_id_is_never_adopted_across_users() {
    let fixture = Fixture::new("mu-adopt");
    let fake = FakePodman::install(&fixture);
    let auth = AuthSettings::header_mode("X-Forwarded-User");
    let server = serve(&fixture, launcher_config(&fixture, &fake, auth));

    // Alice starts a session with an explicit id.
    let response = as_user_json(
        server.addr,
        "/api/sessions",
        "alice",
        r#"{"task":"first","session":"shared-id"}"#,
    );
    assert_eq!(response.status, 201, "body: {}", response.body);

    // Bob naming the same id gets the same 404 as a nonexistent session (no oracle), and
    // nothing runs.
    let before = fake.runs().len();
    let response = as_user_json(
        server.addr,
        "/api/sessions",
        "bob",
        r#"{"task":"second","session":"shared-id"}"#,
    );
    assert_eq!(response.status, 404, "body: {}", response.body);
    assert_eq!(fake.runs().len(), before, "a refused start runs nothing");

    // Alice retrying her own id is a 409: a session record is never reused.
    let response = as_user_json(
        server.addr,
        "/api/sessions",
        "alice",
        r#"{"task":"retry","session":"shared-id"}"#,
    );
    assert_eq!(response.status, 409, "body: {}", response.body);

    // A CLI session directory is not adoptable by anyone, administrator included.
    fixture.write_session("cli-id", "");
    let response = as_user_json(
        server.addr,
        "/api/sessions",
        "alice",
        r#"{"task":"take over","session":"cli-id"}"#,
    );
    assert_eq!(response.status, 409, "body: {}", response.body);
}
