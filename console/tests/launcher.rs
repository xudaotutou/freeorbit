//! The launcher contract, exercised over a real socket with a fake container runtime.
//!
//! `LocalLauncher` runs the operator's runtime as a child process, so these tests put a shell
//! script named `podman` in front of it (via `ORBIT_LAUNCHER_CMD`, an absolute path, so no
//! test mutates its own process-global `PATH` while other tests run in parallel). The script
//! records every argv and whether the gateway key was in its environment, and answers `run`,
//! `rm` and `inspect` in configurable ways. That is enough to prove the things that matter:
//!
//! - a start runs the runtime twice (agent, then gateway in the agent's network namespace),
//!   with the workspace and state mounts and `ORBIT_HOME=/state`;
//! - the provider key reaches the gateway's *environment* only, never an argv and never the
//!   agent;
//! - the generated id is valid, the launch is appended to `launches.jsonl`, and a stop removes
//!   exactly the containers the console started;
//! - a read-only deployment answers 501 and executes nothing.

mod common;

use std::path::PathBuf;

use common::{delete, post_json, Fixture, TestServer, TOKEN};
use orbit_console::config::{LauncherBackend, LauncherSettings};
use orbit_console::ids::validate_session_id;
use orbit_console::launcher::{
    handle_for_session, Launcher, LocalLauncher, SessionStatus, LAUNCHES_FILE,
};
use serde_json::{json, Value};

/// The provider key the fake key file holds. It must never show up in an argv or a log.
const KEY: &str = "sk-launcher-test-do-not-leak-4f2b";

// --- fake podman -------------------------------------------------------------------------

/// One recorded invocation of the fake runtime.
#[derive(Debug, Clone)]
struct Invocation {
    args: Vec<String>,
    /// Whether the fake runtime saw `ORBIT_API_KEY` in its own environment. True only for
    /// the gateway invocation: the key is inherited by the runtime process for that one
    /// container, never placed on a command line.
    key_in_env: bool,
}

impl Invocation {
    fn first(&self) -> &str {
        self.args.first().map(String::as_str).unwrap_or("")
    }

    fn has_arg(&self, arg: &str) -> bool {
        self.args.iter().any(|value| value == arg)
    }

    fn arg_after(&self, flag: &str) -> Option<&str> {
        let index = self.args.iter().position(|value| value == flag)?;
        self.args.get(index + 1).map(String::as_str)
    }
}

/// A fake container runtime: records argv + key presence, answers deterministically.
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

        // Shell braces are doubled for `format!`; `{log}`/`{state}` are the only placeholders.
        let script = format!(
            r#"#!/bin/sh
# Fake podman for console launcher tests: record, then answer.
log='{log}'
state='{state}'
{{
  printf 'INVOCATION\n'
  for arg in "$@"; do printf 'ARG %s\n' "$arg"; done
  if [ -n "${{ORBIT_API_KEY+x}}" ]; then printf 'ENV key=present\n'; else printf 'ENV key=absent\n'; fi
  printf 'END\n'
}} >> "$log"
case "${{1:-}}" in
  run) exit 0 ;;
  rm) exit 0 ;;
  inspect)
    case "$*" in
      *ExitCode*) cat "$state/exit-code" 2>/dev/null || printf '1\n'; exit 0 ;;
    esac
    if [ -f "$state/inspect-fails" ]; then exit 125; fi
    if [ -f "$state/running" ]; then printf 'true\n'; else printf 'false\n'; fi
    exit 0 ;;
  *) exit 0 ;;
esac
"#,
            log = log.display(),
            state = state.display(),
        );
        std::fs::write(&command, script).expect("write the fake podman script");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&command, std::fs::Permissions::from_mode(0o755))
                .expect("make the fake podman executable");
        }
        Self {
            command,
            log,
            state,
            key_file,
        }
    }

    /// Write the provider key file the launcher reads, and return its content.
    fn write_key(&self) -> &'static str {
        std::fs::write(&self.key_file, format!("{KEY}\n")).expect("write the fake key file");
        KEY
    }

    /// Settings for a local launcher pointed at this fake runtime.
    fn settings(&self) -> LauncherSettings {
        LauncherSettings {
            backend: LauncherBackend::Local,
            command: self.command.display().to_string(),
            image: "freeorbit:test".to_string(),
            provider_key_file: Some(self.key_file.clone()),
        }
    }

    fn invocations(&self) -> Vec<Invocation> {
        let Ok(text) = std::fs::read_to_string(&self.log) else {
            return Vec::new();
        };
        let mut invocations = Vec::new();
        let mut current: Option<Invocation> = None;
        for line in text.lines() {
            if line == "INVOCATION" {
                current = Some(Invocation {
                    args: Vec::new(),
                    key_in_env: false,
                });
            } else if line == "END" {
                if let Some(invocation) = current.take() {
                    invocations.push(invocation);
                }
            } else if let Some(invocation) = current.as_mut() {
                if let Some(arg) = line.strip_prefix("ARG ") {
                    invocation.args.push(arg.to_string());
                } else if line == "ENV key=present" {
                    invocation.key_in_env = true;
                }
            }
        }
        invocations
    }

    fn runs(&self) -> Vec<Invocation> {
        self.invocations()
            .into_iter()
            .filter(|invocation| invocation.first() == "run")
            .collect()
    }

    fn set_running(&self, running: bool) {
        let marker = self.state.join("running");
        if running {
            std::fs::write(&marker, "").unwrap();
        } else {
            let _ = std::fs::remove_file(marker);
        }
    }

    fn set_exit_code(&self, code: i32) {
        std::fs::write(self.state.join("exit-code"), format!("{code}\n")).unwrap();
    }

    fn set_inspect_fails(&self, fails: bool) {
        let marker = self.state.join("inspect-fails");
        if fails {
            std::fs::write(&marker, "").unwrap();
        } else {
            let _ = std::fs::remove_file(marker);
        }
    }
}

// --- helpers -----------------------------------------------------------------------------

fn start_session(server: &TestServer, body: &str) -> common::HttpResponse {
    post_json(server.addr, "/api/sessions", Some(TOKEN), body)
}

fn session_id(response: &common::HttpResponse) -> String {
    let handle = response.json();
    handle["session"]
        .as_str()
        .unwrap_or_else(|| panic!("no session id in {handle}"))
        .to_string()
}

fn containers(response: &common::HttpResponse) -> Vec<String> {
    serde_json::from_value(response.json()["containers"].clone()).expect("containers array")
}

fn assert_no_key_anywhere(invocations: &[Invocation]) {
    for invocation in invocations {
        assert!(
            !invocation.args.iter().any(|arg| arg.contains(KEY)),
            "the provider key must never be on a command line: {invocation:?}"
        );
    }
}

// --- tests -------------------------------------------------------------------------------

#[test]
fn local_start_runs_agent_then_gateway_and_keeps_the_key_out_of_the_agent() {
    let fixture = Fixture::new("launcher-start");
    let fake = FakePodman::install(&fixture);
    let key = fake.write_key();
    let server = TestServer::start_with_launcher(&fixture, fake.settings());

    let response = start_session(&server, r#"{"task":"tidy the build"}"#);
    assert_eq!(response.status, 201, "body: {}", response.body);
    let id = session_id(&response);
    validate_session_id(&id).unwrap_or_else(|error| panic!("{id:?} is not a valid id: {error}"));
    assert_eq!(response.json()["backend"], json!("local"));
    let handle_containers = containers(&response);
    assert_eq!(
        handle_containers,
        vec![format!("freeorbit-{id}"), format!("freeorbit-{id}-gateway")]
    );

    let calls = fake.invocations();
    let runs = fake.runs();
    assert_eq!(
        runs.len(),
        2,
        "one agent run and one gateway run: {calls:?}"
    );
    let (agent, gateway) = (&runs[0], &runs[1]);
    assert_eq!(
        agent.arg_after("--name"),
        Some(format!("freeorbit-{id}").as_str()),
        "the agent container runs first, as in container/run.sh"
    );
    assert_eq!(
        gateway.arg_after("--name"),
        Some(format!("freeorbit-{id}-gateway").as_str()),
        "the gateway is the second container"
    );

    // Mounts: the workspace at /work, and /state from the console home read-only with the
    // session directory writable — so the console can read what the agent wrote while the
    // agent cannot rewrite the launch record or a sibling session.
    let home = fixture.home().canonicalize().expect("fixture home");
    let session_dir = home.join("sessions").join(&id);
    let workspace = home.join("workspaces").join(&id);
    for needle in [
        format!(
            "{}:/work:z",
            workspace.canonicalize().expect("workspace").display()
        ),
        format!("{}:/state:ro,z", home.display()),
        format!(
            "{}:/state/sessions/{id}:z",
            session_dir.canonicalize().expect("session dir").display()
        ),
    ] {
        assert!(
            agent.has_arg(&needle),
            "the agent argv must mount {needle:?}: {:?}",
            agent.args
        );
    }
    assert!(agent.has_arg("ORBIT_HOME=/state"), "{:?}", agent.args);
    assert!(agent.has_arg("ORBIT_WORKDIR=/work"), "{:?}", agent.args);
    assert!(agent.has_arg("freeorbit:test"), "{:?}", agent.args);
    // The agent command is `<image> run --session <id> <task>`.
    assert_eq!(
        agent.args[agent.args.len() - 4..].to_vec(),
        vec![
            "run".to_string(),
            "--session".to_string(),
            id.clone(),
            "tidy the build".to_string()
        ],
        "{:?}",
        agent.args
    );
    assert_eq!(
        agent.args.last().map(String::as_str),
        Some("tidy the build")
    );

    // The gateway shares the agent's network namespace and gets the key *by name*.
    assert!(
        gateway.has_arg(&format!("--network=container:freeorbit-{id}")),
        "{:?}",
        gateway.args
    );
    assert!(
        gateway.has_arg("ORBIT_GATEWAY_LISTEN=127.0.0.1:18990"),
        "{:?}",
        gateway.args
    );
    let key_index = gateway
        .args
        .iter()
        .position(|arg| arg == "ORBIT_API_KEY")
        .expect("the gateway's argv names the key variable");
    assert_eq!(gateway.args[key_index - 1], "-e", "{:?}", gateway.args);

    // Key isolation: the value is in the gateway runtime's environment, never an argv, and
    // the agent runtime's environment does not have it at all.
    assert!(
        gateway.key_in_env,
        "the gateway runtime must inherit the key"
    );
    assert!(
        !agent.key_in_env,
        "the agent invocation must not have the key in its environment: {agent:?}"
    );
    assert!(
        !agent.args.iter().any(|arg| arg.contains("ORBIT_API_KEY")),
        "the agent argv must not mention the key at all: {:?}",
        agent.args
    );
    assert_no_key_anywhere(&calls);
    assert!(!calls
        .iter()
        .any(|call| call.args.iter().any(|arg| arg.as_str() == key)));
}

#[test]
fn a_generated_session_id_is_valid_and_the_launch_is_recorded() {
    let fixture = Fixture::new("launcher-record");
    let fake = FakePodman::install(&fixture);
    fake.write_key();
    let server = TestServer::start_with_launcher(&fixture, fake.settings());

    let response = start_session(&server, r#"{"task":"tidy the build"}"#);
    assert_eq!(response.status, 201, "body: {}", response.body);
    let id = session_id(&response);
    validate_session_id(&id).expect("a generated id must pass ids::validate_session_id");
    let parts: Vec<&str> = id.split('-').collect();
    assert_eq!(parts.len(), 2, "{id:?} must be <seconds>-<6 hex>");
    assert!(
        parts[1].len() == 6
            && parts[1]
                .chars()
                .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c)),
        "{id:?} must end in 6 lowercase hex digits"
    );
    assert!(
        id.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
        "{id:?} must only contain [a-z0-9-]"
    );

    // The session record the console will read and the workspace the model writes exist.
    let home = fixture.home().canonicalize().expect("fixture home");
    assert!(home.join("sessions").join(&id).is_dir());
    assert!(home.join("workspaces").join(&id).is_dir());

    // And the launch is appended to the console's own evidence file.
    let record_path = home.join(LAUNCHES_FILE);
    let text = std::fs::read_to_string(&record_path).expect("launches.jsonl was written");
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 1, "one launch, one line: {text}");
    let record: Value = serde_json::from_str(lines[0]).expect("a valid launch record");
    assert_eq!(record["session"], json!(id));
    assert_eq!(record["backend"], json!("local"));
    assert_eq!(record["task"], json!("tidy the build"));
    assert_eq!(
        record["containers"],
        json!(containers(&response)),
        "the record names what the launcher started"
    );
    assert!(
        record["ts"].as_u64().unwrap_or(0) > 0,
        "the record is timestamped: {record}"
    );
}

#[test]
fn an_explicit_session_id_and_model_are_used_and_an_invalid_one_is_refused() {
    let fixture = Fixture::new("launcher-explicit-id");
    let fake = FakePodman::install(&fixture);
    fake.write_key();
    let server = TestServer::start_with_launcher(&fixture, fake.settings());

    let response = start_session(
        &server,
        r#"{"task":"tidy the build","session":"nightly-abc123","model":"test-model"}"#,
    );
    assert_eq!(response.status, 201, "body: {}", response.body);
    assert_eq!(session_id(&response), "nightly-abc123");
    let agent = &fake.runs()[0];
    assert!(
        agent.has_arg("ORBIT_MODEL=test-model"),
        "the requested model reaches the agent: {:?}",
        agent.args
    );
    let records = std::fs::read_to_string(fixture.home().join(LAUNCHES_FILE)).unwrap();
    assert!(
        records.contains("\"session\":\"nightly-abc123\""),
        "{records}"
    );

    // Invalid ids are refused before anything runs, and so is a blank task.
    for body in [
        r#"{"task":"tidy the build","session":"../escape"}"#,
        r#"{"task":"tidy the build","session":"a/b"}"#,
        r#"{"task":"   "}"#,
    ] {
        let response = start_session(&server, body);
        assert_eq!(
            response.status, 400,
            "{body} must be a 400, got {}: {}",
            response.status, response.body
        );
    }
    // Only the one valid start reached the runtime.
    assert_eq!(
        fake.runs().len(),
        2,
        "nothing but the valid start may execute a container: {:?}",
        fake.invocations()
    );
}

#[test]
fn delete_removes_exactly_the_containers_the_console_started() {
    let fixture = Fixture::new("launcher-delete");
    let fake = FakePodman::install(&fixture);
    fake.write_key();
    let server = TestServer::start_with_launcher(&fixture, fake.settings());

    let started = start_session(&server, r#"{"task":"tidy the build"}"#);
    assert_eq!(started.status, 201, "body: {}", started.body);
    let id = session_id(&started);
    let expected: Vec<String> = containers(&started);

    let response = delete(server.addr, &format!("/api/sessions/{id}"), Some(TOKEN));
    assert_eq!(response.status, 200, "body: {}", response.body);
    assert_eq!(response.json()["ok"], json!(true));
    assert_eq!(response.json()["stopped"], json!(expected));

    let calls = fake.invocations();
    let removed: Vec<&Invocation> = calls
        .iter()
        .filter(|invocation| invocation.first() == "rm")
        .collect();
    assert_eq!(removed.len(), 1, "one rm call removes both containers");
    let rm = removed[0];
    assert!(
        rm.has_arg("-f"),
        "the runtime must not wait on a stop: {:?}",
        rm.args
    );
    for name in &expected {
        assert!(rm.has_arg(name), "{:?} must include {name}", rm.args);
    }
}

#[test]
fn delete_refuses_a_session_the_console_did_not_start() {
    let fixture = Fixture::new("launcher-delete-foreign");
    let fake = FakePodman::install(&fixture);
    fake.write_key();
    // A session that exists on disk but has no launch record: started by hand, or by another
    // console. The console has no honest way to stop it.
    fixture.write_session("by-hand", "");
    let server = TestServer::start_with_launcher(&fixture, fake.settings());

    let response = delete(server.addr, "/api/sessions/by-hand", Some(TOKEN));
    assert_eq!(response.status, 409, "body: {}", response.body);
    let error = response.json()["error"].as_str().unwrap_or("").to_string();
    assert!(
        error.contains("was not started by this console"),
        "the 409 must say why: {error}"
    );

    // An id with no directory at all is a 404, not a 409: there is nothing to conflict with.
    let response = delete(server.addr, "/api/sessions/never-existed", Some(TOKEN));
    assert_eq!(response.status, 404, "body: {}", response.body);

    assert!(
        fake.invocations().is_empty(),
        "a refused stop must run nothing: {:?}",
        fake.invocations()
    );
}

#[test]
fn a_read_only_deployment_answers_501_and_runs_nothing() {
    let fixture = Fixture::new("launcher-none");
    let fake = FakePodman::install(&fixture);
    fake.write_key();
    // Noop is chosen by the configuration, not by the command; point the command at the fake
    // anyway so a bug that runs it would be visible.
    let settings = LauncherSettings {
        backend: LauncherBackend::None,
        ..fake.settings()
    };
    let server = TestServer::start_with_launcher(&fixture, settings);

    let response = start_session(&server, r#"{"task":"tidy the build"}"#);
    assert_eq!(response.status, 501, "body: {}", response.body);
    let error = response.json()["error"].as_str().unwrap_or("").to_string();
    assert!(
        error.contains("does not start sessions"),
        "the 501 must be explicit: {error}"
    );

    // A stop is refused the same way: this deployment never started anything.
    let response = delete(server.addr, "/api/sessions/whatever", Some(TOKEN));
    assert_eq!(response.status, 501, "body: {}", response.body);

    assert!(
        fake.invocations().is_empty(),
        "a read-only deployment must execute nothing: {:?}",
        fake.invocations()
    );
    assert!(
        !fixture.home().join(LAUNCHES_FILE).exists(),
        "a read-only deployment must not write a launch record"
    );
}

#[test]
fn local_start_without_a_key_file_fails_before_running_anything() {
    let fixture = Fixture::new("launcher-no-key");
    let fake = FakePodman::install(&fixture);
    let settings = LauncherSettings {
        provider_key_file: None,
        ..fake.settings()
    };
    let server = TestServer::start_with_launcher(&fixture, settings);

    let response = start_session(&server, r#"{"task":"tidy the build"}"#);
    assert_eq!(response.status, 500, "body: {}", response.body);
    let error = response.json()["error"].as_str().unwrap_or("").to_string();
    assert!(
        error.contains("provider key file"),
        "the error must name the missing key file: {error}"
    );
    assert!(
        fake.invocations().is_empty(),
        "no container is started without the gateway's key: {:?}",
        fake.invocations()
    );
}

#[tokio::test]
async fn status_parses_running_exited_and_unknown() {
    let fixture = Fixture::new("launcher-status");
    let fake = FakePodman::install(&fixture);
    fake.write_key();
    let launcher = LocalLauncher::new(fake.settings(), fixture.home().to_path_buf());
    let handle = handle_for_session("status-check").expect("a valid handle");

    fake.set_running(true);
    assert_eq!(
        launcher.status(&handle).await.unwrap(),
        SessionStatus::Running
    );

    fake.set_running(false);
    fake.set_exit_code(7);
    assert_eq!(
        launcher.status(&handle).await.unwrap(),
        SessionStatus::Exited { code: 7 }
    );

    // An inspect that fails is Unknown: the console never guesses liveness from a transcript.
    fake.set_inspect_fails(true);
    assert_eq!(
        launcher.status(&handle).await.unwrap(),
        SessionStatus::Unknown
    );

    // A runtime that cannot be executed at all is Unknown too, not an error to the caller.
    let missing = LocalLauncher::new(
        LauncherSettings {
            command: "/nonexistent/container-runtime".to_string(),
            ..fake.settings()
        },
        fixture.home().to_path_buf(),
    );
    assert_eq!(
        missing.status(&handle).await.unwrap(),
        SessionStatus::Unknown
    );
}

/// A guard against the tests themselves silently losing the "record is where the console
/// looks" property: `read_launch` must find a record the launcher wrote.
#[test]
fn the_launch_record_is_readable_and_shaped_as_documented() {
    use orbit_console::launcher::read_launch;

    let fixture = Fixture::new("launcher-read-record");
    let fake = FakePodman::install(&fixture);
    fake.write_key();
    let server = TestServer::start_with_launcher(&fixture, fake.settings());
    let started = start_session(&server, r#"{"task":"tidy the build"}"#);
    assert_eq!(started.status, 201, "body: {}", started.body);
    let id = session_id(&started);

    let record = read_launch(fixture.home(), &id)
        .expect("blameless read")
        .expect("the launch was recorded");
    assert_eq!(record.session, id);
    assert_eq!(record.backend, "local");
    assert_eq!(record.task, "tidy the build");
    assert_eq!(record.containers, containers(&started));
    assert!(record.ts > 0);
    assert_eq!(read_launch(fixture.home(), "never-started").unwrap(), None);
}
