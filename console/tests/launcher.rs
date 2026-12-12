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

use common::{delete, post, post_json, Fixture, TestServer, TOKEN};
use orbit_console::config::{Config, LauncherBackend, LauncherSettings};
use orbit_console::ids::validate_session_id;
use orbit_console::launcher::{
    from_config, handle_for_backend, handle_for_session, pod_name, read_launch,
    session_label_value, K8sLauncher, Launcher, LocalLauncher, SessionStatus, APP_NAME_LABEL,
    BACKEND_K8S, GATEWAY_CONTAINER, KEY_SECRET_FIELD, LAUNCHES_FILE, MANAGED_BY_LABEL,
    SESSION_LABEL,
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
            namespace: Some("freeorbit".to_string()),
            ..LauncherSettings::default()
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

    // Mounts: the workspace as a read-only **seed** (the session works on a copy), /state
    // from the console home read-only with the session directory and the workspace copy
    // writable, and the human's side read-only outside both — so the console can read what
    // the agent wrote while the agent cannot rewrite the launch record, a sibling session, or
    // a message in a person's voice.
    let home = fixture.home().canonicalize().expect("fixture home");
    let session_dir = home.join("sessions").join(&id);
    let workspace = home.join("workspaces").join(&id);
    let human = home.join("human").join(&id);
    for needle in [
        format!(
            "{}:/work:ro,z",
            workspace.canonicalize().expect("workspace").display()
        ),
        format!("{}:/state:ro,z", home.display()),
        format!(
            "{}:/state/sessions/{id}:z",
            session_dir.canonicalize().expect("session dir").display()
        ),
        format!(
            "{}:/state/ephemeral/{id}:z",
            home.join("ephemeral").join(&id).canonicalize().expect("ephemeral").display()
        ),
        format!(
            "{}:/human:ro,z",
            human.canonicalize().expect("human dir").display()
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
    // The two properties the console path used to lose: a copy instead of the real tree, and
    // a human channel the session cannot write.
    assert!(agent.has_arg("ORBIT_EPHEMERAL=1"), "{:?}", agent.args);
    assert!(agent.has_arg("ORBIT_HUMAN_DIR=/human"), "{:?}", agent.args);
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

/// `ETXTBSY` is transient, and Linux produces it for reasons that have nothing to do with a
/// test suite: `execve` refuses a file that any process holds open for writing, so an operator
/// upgrading `podman` in place can hit it. Failing the launch is the wrong answer.
///
/// This reproduces the condition deterministically by holding the fake runtime open for writing
/// longer than one attempt: without the retry the status is `Unknown` (the spawn failed), with it
/// the launch comes out the other side.
#[tokio::test]
async fn a_runtime_that_is_being_written_is_waited_out_not_treated_as_missing() {
    let fixture = Fixture::new("launcher-busy-binary");
    let fake = FakePodman::install(&fixture);
    fake.write_key();
    fake.set_running(true);
    let launcher = LocalLauncher::new(fake.settings(), fixture.home().to_path_buf());
    let handle = handle_for_session("busy-check").expect("a valid handle");

    // Linux refuses to exec a file that is open for writing anywhere — including here, in the
    // process that is about to exec it.
    let writer = std::fs::OpenOptions::new()
        .write(true)
        .open(&fake.command)
        .expect("hold the fake runtime open for writing");
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(35)).await;
        drop(writer);
    });

    assert_eq!(
        launcher.status(&handle).await.unwrap(),
        SessionStatus::Running,
        "a binary that is busy for a moment is waited out, not reported as unrunnable"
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

// =========================================================================================
// K8sLauncher: one Pod per session through a fake `kubectl`
// =========================================================================================
//
// The backend runs `kubectl` as a child process, so the fake is a shell script on
// `ORBIT_LAUNCHER_CMD`: it records every argv, every stdin and whether the gateway key was
// in its own environment, then answers `create`, `get` and `delete` from marker files. No
// cluster is needed to prove the manifest shape, the key's single home, the label rule or the
// phase mapping.

/// One recorded `kubectl` invocation.
#[derive(Debug, Clone)]
struct KubectlCall {
    number: usize,
    args: Vec<String>,
    /// Whether the fake `kubectl` saw the gateway key in its own environment. It must never.
    key_in_env: bool,
}

impl KubectlCall {
    fn subcommand(&self) -> &str {
        self.args
            .iter()
            .find(|arg| matches!(arg.as_str(), "create" | "get" | "delete"))
            .map(String::as_str)
            .unwrap_or("")
    }

    fn has_arg(&self, arg: &str) -> bool {
        self.args.iter().any(|value| value == arg)
    }
}

/// A fake `kubectl` that records calls + stdin and answers deterministically.
struct FakeKubectl {
    command: PathBuf,
    state: PathBuf,
    log: PathBuf,
    key_file: PathBuf,
}

impl FakeKubectl {
    fn install(fixture: &Fixture) -> Self {
        let root = fixture.home().join("fake-kubectl");
        let bin = root.join("bin");
        let state = root.join("state");
        std::fs::create_dir_all(&bin).expect("create fake kubectl bin");
        std::fs::create_dir_all(&state).expect("create fake kubectl state");
        let log = root.join("invocations.log");
        let command = bin.join("kubectl");
        let key_file = fixture.home().join("provider.key");

        // Braces are doubled for `format!`; `{log}`/`{state}` are the only placeholders.
        let script = format!(
            r#"#!/bin/sh
state='{state}'
log='{log}'
n=0
if [ -f "$state/count" ]; then n=$(cat "$state/count"); fi
n=$((n + 1))
printf '%s\n' "$n" > "$state/count"
{{
  printf 'INVOCATION %s\n' "$n"
  for arg in "$@"; do printf 'ARG %s\n' "$arg"; done
  if [ -n "${{ORBIT_API_KEY+x}}" ]; then printf 'ENV key=present\n'; else printf 'ENV key=absent\n'; fi
  printf 'END\n'
}} >> "$log"
cat > "$state/stdin.$n"
sub=
for arg in "$@"; do
  case "$arg" in create|get|delete) sub=$arg; break ;; esac
done
case "$sub" in
  create)
    if [ -f "$state/create-fails" ]; then
      printf 'error: error validating "STDIN": the Pod is invalid\n' >&2
      exit 1
    fi
    printf 'pod/freeorbit-created\n'
    exit 0 ;;
  get)
    if [ -f "$state/get-fails" ]; then
      printf 'Error from server (Forbidden): pods is forbidden\n' >&2
      exit 1
    fi
    if [ -f "$state/pod.json" ]; then cat "$state/pod.json"; exit 0; fi
    printf 'Error from server (NotFound): pods "freeorbit-x" not found\n' >&2
    exit 1 ;;
  delete)
    if [ -f "$state/delete-fails" ]; then
      printf 'Error from server (Forbidden): pods is forbidden\n' >&2
      exit 1
    fi
    printf 'pod deleted\n'
    exit 0 ;;
  *) exit 0 ;;
esac
"#,
            state = state.display(),
            log = log.display(),
        );
        std::fs::write(&command, script).expect("write the fake kubectl script");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&command, std::fs::Permissions::from_mode(0o755))
                .expect("make the fake kubectl executable");
        }
        Self {
            command,
            state,
            log,
            key_file,
        }
    }

    fn write_key(&self) -> &'static str {
        std::fs::write(&self.key_file, format!("{KEY}\n")).expect("write the fake key file");
        KEY
    }

    /// Settings for a `k8s` launcher that inlines the key file.
    fn settings(&self) -> LauncherSettings {
        LauncherSettings {
            backend: LauncherBackend::K8s,
            command: self.command.display().to_string(),
            image: "freeorbit:test".to_string(),
            provider_key_file: Some(self.key_file.clone()),
            namespace: Some("freeorbit".to_string()),
            ..LauncherSettings::default()
        }
    }

    /// Settings for a `k8s` launcher whose session record and ledger live on claims, so they
    /// outlive the Pod instead of vanishing with an `emptyDir`.
    fn durable_settings(&self, state_pvc: &str, audit_pvc: &str) -> LauncherSettings {
        LauncherSettings {
            state_pvc: Some(state_pvc.to_string()),
            audit_pvc: Some(audit_pvc.to_string()),
            ..self.settings()
        }
    }

    /// Settings for a `k8s` launcher that references an existing Secret instead.
    fn secret_settings(&self, secret: &str) -> LauncherSettings {
        LauncherSettings {
            key_secret: Some(secret.to_string()),
            ..self.settings()
        }
    }

    fn launcher(&self, fixture: &Fixture) -> K8sLauncher {
        K8sLauncher::new(self.settings(), fixture.home().to_path_buf())
            .expect("a valid fake kubectl configuration")
    }

    fn calls(&self) -> Vec<KubectlCall> {
        let Ok(text) = std::fs::read_to_string(&self.log) else {
            return Vec::new();
        };
        let mut calls = Vec::new();
        let mut current: Option<KubectlCall> = None;
        for line in text.lines() {
            if let Some(number) = line.strip_prefix("INVOCATION ") {
                current = Some(KubectlCall {
                    number: number.parse().expect("an invocation number"),
                    args: Vec::new(),
                    key_in_env: false,
                });
            } else if line == "END" {
                if let Some(call) = current.take() {
                    calls.push(call);
                }
            } else if let Some(call) = current.as_mut() {
                if let Some(arg) = line.strip_prefix("ARG ") {
                    call.args.push(arg.to_string());
                } else if line == "ENV key=present" {
                    call.key_in_env = true;
                }
            }
        }
        calls
    }

    fn calls_with(&self, subcommand: &str) -> Vec<KubectlCall> {
        self.calls()
            .into_iter()
            .filter(|call| call.subcommand() == subcommand)
            .collect()
    }

    /// The bytes `kubectl` read on stdin for invocation `number`.
    fn stdin(&self, number: usize) -> String {
        std::fs::read_to_string(self.state.join(format!("stdin.{number}"))).unwrap_or_default()
    }

    /// The Pod manifest the single `create` call received.
    fn manifest(&self) -> Value {
        let creates = self.calls_with("create");
        assert_eq!(creates.len(), 1, "exactly one create: {:?}", self.calls());
        serde_json::from_str(&self.stdin(creates[0].number)).unwrap_or_else(|error| {
            panic!(
                "the create stdin must be JSON ({error}): {}",
                self.stdin(creates[0].number)
            )
        })
    }

    fn write_pod(&self, session: &str, phase: &str, exit: Option<i32>, managed: bool) {
        let name = pod_name(session).expect("a valid pod name");
        let labels = if managed {
            json!({
                APP_NAME_LABEL: "freeorbit",
                MANAGED_BY_LABEL: "console",
                SESSION_LABEL: session_label_value(session).expect("a label value"),
            })
        } else {
            // Some other controller's Pod: same app, no ownership labels.
            json!({ "app": "somebody-else" })
        };
        let mut status = json!({ "phase": phase });
        if let Some(code) = exit {
            status["containerStatuses"] = json!([{
                "name": "agent",
                "state": { "terminated": { "exitCode": code } },
            }]);
        }
        let pod = json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": { "name": name, "labels": labels },
            "status": status,
        });
        std::fs::write(self.state.join("pod.json"), pod.to_string()).expect("write the fake Pod");
    }

    fn clear_pod(&self) {
        let _ = std::fs::remove_file(self.state.join("pod.json"));
    }

    fn set_flag(&self, name: &str) {
        std::fs::write(self.state.join(name), "").expect("write a marker");
    }
}

// --- manifest helpers ---------------------------------------------------------------------

/// The containers array of a Pod manifest.
fn pod_containers(manifest: &Value) -> &Vec<Value> {
    manifest["spec"]["containers"]
        .as_array()
        .expect("the Pod has a containers array")
}

fn container<'a>(manifest: &'a Value, name: &str) -> &'a Value {
    pod_containers(manifest)
        .iter()
        .find(|container| container["name"].as_str() == Some(name))
        .unwrap_or_else(|| panic!("no {name} container in {manifest}"))
}

fn env_entry<'a>(container: &'a Value, name: &str) -> Option<&'a Value> {
    container["env"]
        .as_array()?
        .iter()
        .find(|entry| entry["name"].as_str() == Some(name))
}

fn env_value(container: &Value, name: &str) -> Option<String> {
    env_entry(container, name)
        .and_then(|entry| entry["value"].as_str())
        .map(str::to_string)
}

fn volume_names(manifest: &Value) -> Vec<String> {
    manifest["spec"]["volumes"]
        .as_array()
        .expect("volumes")
        .iter()
        .map(|volume| volume["name"].as_str().unwrap_or("").to_string())
        .collect()
}

/// DNS-1123 label: lowercase alphanumerics and `-`, alphanumeric ends, at most 63 chars.
fn is_dns1123_label(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 63
        && value.starts_with(|c: char| c.is_ascii_alphanumeric())
        && value.ends_with(|c: char| c.is_ascii_alphanumeric())
        && value
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// A `Config` built from a variable table, for the startup tests.
fn config_from(vars: &[(&str, &str)]) -> orbit_console::config::Config {
    let owned: Vec<(String, String)> = vars
        .iter()
        .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
        .collect();
    Config::from_source(
        move |name| {
            owned
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.clone())
        },
        None,
    )
    .expect("the test configuration is valid")
}

fn assert_container_hardened(container: &Value) {
    let security = &container["securityContext"];
    assert_eq!(
        security["allowPrivilegeEscalation"],
        json!(false),
        "{container}"
    );
    assert_eq!(
        security["readOnlyRootFilesystem"],
        json!(true),
        "{container}"
    );
    assert_eq!(security["runAsNonRoot"], json!(true), "{container}");
    assert_eq!(security["runAsUser"], json!(1000), "{container}");
    assert_eq!(
        security["capabilities"]["drop"],
        json!(["ALL"]),
        "{container}"
    );
    assert_eq!(
        security["seccompProfile"]["type"],
        json!("RuntimeDefault"),
        "{container}"
    );
}

// --- tests --------------------------------------------------------------------------------

#[test]
fn k8s_start_creates_one_pod_and_the_key_is_only_in_the_gateway() {
    let fixture = Fixture::new("k8s-start");
    let fake = FakeKubectl::install(&fixture);
    let key = fake.write_key();
    let server = TestServer::start_with_launcher(&fixture, fake.settings());

    let response = start_session(&server, r#"{"task":"tidy the build","model":"test-model"}"#);
    assert_eq!(response.status, 201, "body: {}", response.body);
    let id = session_id(&response);
    validate_session_id(&id).unwrap_or_else(|error| panic!("{id:?} is invalid: {error}"));
    assert_eq!(response.json()["backend"], json!(BACKEND_K8S));

    let pod = pod_name(&id).expect("a valid Pod name");
    assert_eq!(containers(&response), vec![pod.clone()]);
    assert!(pod.starts_with("freeorbit-"), "{pod}");
    assert!(is_dns1123_label(&pod), "{pod:?} must be a DNS-1123 label");

    // One `kubectl create -f -`, with the manifest on stdin only.
    let creates = fake.calls_with("create");
    assert_eq!(creates.len(), 1, "one create: {:?}", fake.calls());
    assert!(creates[0].has_arg("-f"), "{:?}", creates[0].args);
    assert!(creates[0].has_arg("-"), "{:?}", creates[0].args);
    assert_eq!(
        &creates[0].args[..2],
        &["--namespace".to_string(), "freeorbit".to_string()],
        "the configured namespace prefixes every kubectl call: {:?}",
        creates[0].args
    );

    let manifest = fake.manifest();
    assert_eq!(manifest["apiVersion"], json!("v1"));
    assert_eq!(manifest["kind"], json!("Pod"));
    assert_eq!(manifest["metadata"]["name"], json!(pod));
    assert_eq!(
        manifest["metadata"]["labels"][APP_NAME_LABEL],
        json!("freeorbit")
    );
    assert_eq!(
        manifest["metadata"]["labels"][MANAGED_BY_LABEL],
        json!("console")
    );
    assert_eq!(
        manifest["metadata"]["labels"][SESSION_LABEL],
        json!(session_label_value(&id).unwrap())
    );

    // Pod shape: one-shot, shared network namespace, no process namespace, no API token.
    let spec = &manifest["spec"];
    assert_eq!(spec["restartPolicy"], json!("Never"));
    assert_eq!(spec["shareProcessNamespace"], json!(false));
    assert_eq!(spec["automountServiceAccountToken"], json!(false));
    assert_eq!(spec["securityContext"]["runAsNonRoot"], json!(true));
    assert_eq!(spec["securityContext"]["runAsUser"], json!(1000));
    assert_eq!(spec["securityContext"]["fsGroup"], json!(1000));
    assert_eq!(
        spec["securityContext"]["seccompProfile"]["type"],
        json!("RuntimeDefault")
    );
    assert_eq!(pod_containers(&manifest).len(), 2, "agent + gateway");

    // The agent container: the runtime invocation, no key, its own resources.
    let agent = container(&manifest, "agent");
    assert_eq!(agent["image"], json!("freeorbit:test"));
    assert_eq!(agent["imagePullPolicy"], json!("IfNotPresent"));
    assert_eq!(
        agent["command"],
        json!(["orbitd", "run", "--session", id, "tidy the build"]),
        "the agent command is exactly the runtime invocation"
    );
    assert_eq!(agent["env"][0]["name"], json!("ORBIT_LLM_PROXY"));
    assert_eq!(env_value(agent, "ORBIT_HOME").as_deref(), Some("/state"));
    assert_eq!(env_value(agent, "ORBIT_WORKDIR").as_deref(), Some("/work"));
    // The same two properties the local backend now has: the workspace is a read-only seed
    // and the person's side is read-only, so a Pod session cannot destroy the tree or speak
    // in a person's voice.
    assert_eq!(
        env_value(agent, "ORBIT_EPHEMERAL").as_deref(),
        Some("1"),
        "the session must work on a copy"
    );
    assert_eq!(
        env_value(agent, "ORBIT_HUMAN_DIR").as_deref(),
        Some("/human"),
        "the host must read the human channel from the read-only mount"
    );
    let agent_mounts = agent["volumeMounts"].as_array().expect("mounts");
    let mount = |name: &str| {
        agent_mounts
            .iter()
            .find(|mount| mount["name"] == json!(name))
            .unwrap_or_else(|| panic!("no {name} mount: {agent_mounts:?}"))
    };
    assert_eq!(
        mount("workspace")["readOnly"],
        json!(true),
        "the workspace is a seed, never a writable mount of the real tree"
    );
    assert_eq!(
        mount("human")["readOnly"],
        json!(true),
        "nothing inside the Pod may write the human's side"
    );
    assert_eq!(
        env_value(agent, "ORBIT_MODEL").as_deref(),
        Some("test-model")
    );
    assert_eq!(
        env_value(agent, "ORBIT_API_BASE").as_deref(),
        Some("http://127.0.0.1:18990/v1")
    );
    assert!(
        env_entry(agent, "ORBIT_API_KEY").is_none(),
        "the agent container must have no key variable: {agent}"
    );
    assert!(
        !agent.to_string().contains(key),
        "the key's value must not appear anywhere in the agent container"
    );
    assert_eq!(agent["resources"]["requests"]["cpu"], json!("250m"));
    assert_eq!(agent["resources"]["limits"]["memory"], json!("2Gi"));
    assert_container_hardened(agent);

    // The gateway container: the same image, the key, and nothing of the agent's mounts.
    let gateway = container(&manifest, GATEWAY_CONTAINER);
    assert_eq!(gateway["image"], json!("freeorbit:test"));
    assert_eq!(
        gateway["command"],
        json!(["/usr/local/bin/orbit-llm-gateway"])
    );
    assert_eq!(
        env_value(gateway, "ORBIT_API_KEY").as_deref(),
        Some(key),
        "the gateway is the key's only home in the Pod"
    );
    assert!(env_entry(gateway, "ORBIT_API_KEY").unwrap()["valueFrom"].is_null());
    assert_eq!(
        env_value(gateway, "ORBIT_GATEWAY_LISTEN").as_deref(),
        Some("127.0.0.1:18990")
    );
    assert_eq!(
        env_value(gateway, "ORBIT_GATEWAY_EXIT_FILE").as_deref(),
        Some("/session/agent.done")
    );
    assert_eq!(
        env_value(gateway, "ORBIT_AUDIT_FILE").as_deref(),
        Some("/audit/usage.jsonl")
    );
    assert_container_hardened(gateway);

    // Volumes: workspace and state are separate, and skills/mcp are read-only mounts.
    let volumes = volume_names(&manifest);
    for name in [
        "workspace",
        "state",
        "tmp",
        "session",
        "audit",
        "skills",
        "mcp",
    ] {
        assert!(
            volumes.contains(&name.to_string()),
            "no {name} volume: {volumes:?}"
        );
    }
    let agent_mounts = agent["volumeMounts"].as_array().unwrap();
    assert!(agent_mounts
        .iter()
        .any(|mount| mount["name"] == json!("state") && mount["mountPath"] == json!("/state")));
    assert!(agent_mounts
        .iter()
        .any(|mount| mount["name"] == json!("workspace") && mount["mountPath"] == json!("/work")));
    assert!(agent_mounts
        .iter()
        .any(|mount| mount["name"] == json!("skills") && mount["readOnly"] == json!(true)));
    assert!(agent_mounts
        .iter()
        .any(|mount| mount["name"] == json!("mcp") && mount["readOnly"] == json!(true)));
    // The key's container never mounts the workspace or the state volume.
    let gateway_mount_names: Vec<&str> = gateway["volumeMounts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|mount| mount["name"].as_str().unwrap_or(""))
        .collect();
    assert!(
        !gateway_mount_names.contains(&"workspace"),
        "{gateway_mount_names:?}"
    );
    assert!(
        !gateway_mount_names.contains(&"state"),
        "{gateway_mount_names:?}"
    );

    // The key never reaches a command line or kubectl's environment.
    for call in fake.calls() {
        assert!(
            !call.args.iter().any(|arg| arg.contains(key)),
            "the key must never be in kubectl's argv: {call:?}"
        );
        assert!(
            !call.key_in_env,
            "kubectl's environment must not carry the key: {call:?}"
        );
        assert!(
            !fake.stdin(call.number).contains(key) || call.subcommand() == "create",
            "only the create manifest may carry the key: {call:?}"
        );
    }
    // The manifest is on stdin; no other call gets the key.
    for call in fake
        .calls_with("get")
        .iter()
        .chain(fake.calls_with("delete").iter())
    {
        assert!(!fake.stdin(call.number).contains(key), "{call:?}");
    }

    // The launch record shares launches.jsonl with the local backend and names the Pod.
    let record = read_launch(fixture.home(), &id)
        .expect("readable launch record")
        .expect("the launch was recorded");
    assert_eq!(record.backend, BACKEND_K8S);
    assert_eq!(record.task, "tidy the build");
    assert_eq!(record.containers, vec![pod]);
}

/// The record and the ledger must not die with the Pod.
///
/// An `emptyDir` makes "the session is data you can read afterwards" false on Kubernetes, and
/// it makes the ledger — the authoritative record of what a session spent — disappear with the
/// session it describes. A claim is how the operator keeps the promise the single-host
/// deployment keeps for free.
#[test]
fn k8s_volumes_become_claims_when_the_operator_configures_them() {
    let fixture = Fixture::new("k8s-durable");
    let fake = FakeKubectl::install(&fixture);
    fake.write_key();
    let server = TestServer::start_with_launcher(
        &fixture,
        fake.durable_settings("session-records", "usage-ledger"),
    );

    let response = start_session(&server, r#"{"task":"keep the record"}"#);
    assert_eq!(response.status, 201, "body: {}", response.body);

    let manifest = fake.manifest();
    let volumes = manifest["spec"]["volumes"].as_array().expect("volumes");
    let volume = |name: &str| {
        volumes
            .iter()
            .find(|volume| volume["name"] == json!(name))
            .unwrap_or_else(|| panic!("no {name} volume: {volumes:?}"))
    };
    assert_eq!(
        volume("state")["persistentVolumeClaim"]["claimName"],
        json!("session-records"),
        "the session record needs a claim, or it dies with the Pod"
    );
    assert_eq!(
        volume("audit")["persistentVolumeClaim"]["claimName"],
        json!("usage-ledger"),
        "the ledger is the spend record; an emptyDir would erase it"
    );
    // The defaults still work for a deployment that does not want to keep anything.
    let plain = Fixture::new("k8s-empty-ok");
    let fake_plain = FakeKubectl::install(&plain);
    fake_plain.write_key();
    let plain_server = TestServer::start_with_launcher(&plain, fake_plain.settings());
    assert_eq!(
        start_session(&plain_server, r#"{"task":"nothing durable"}"#).status,
        201
    );
    let plain_manifest = fake_plain.manifest();
    let plain_state = plain_manifest["spec"]["volumes"]
        .as_array()
        .expect("volumes")
        .iter()
        .find(|volume| volume["name"] == json!("state"))
        .expect("a state volume");
    assert_eq!(
        plain_state["emptyDir"],
        json!({}),
        "without a claim the default is still an emptyDir: {plain_state}"
    );
}

/// The person's words must land where the agent reads them read-only, not in the one
/// directory the model can write.
///
/// This is the property the launcher path used to lose: the host falls back to
/// `<session>/human/inbox.jsonl` (the session directory is writable, because the transcript
/// lives there), so a launched session could speak in a person's voice.
#[test]
fn a_launched_session_has_its_human_channel_outside_the_session_directory() {
    let fixture = Fixture::new("launcher-human");
    let fake = FakePodman::install(&fixture);
    fake.write_key();
    let server = TestServer::start_with_launcher(&fixture, fake.settings());

    let started = start_session(&server, r#"{"task":"listen to a person"}"#);
    assert_eq!(started.status, 201, "body: {}", started.body);
    let id = session_id(&started);

    let home = fixture.home();
    let human = home.join("human").join(&id);
    assert!(
        human.is_dir(),
        "the launch must create the human channel: {}",
        human.display()
    );
    assert!(
        home.join("ephemeral").join(&id).is_dir(),
        "the launch must create the workspace copy's directory"
    );

    let response = post_json(
        server.addr,
        &format!("/api/sessions/{id}/messages"),
        Some(TOKEN),
        r#"{"text":"use make -j4"}"#,
    );
    assert_eq!(response.status, 200, "body: {}", response.body);
    let written = std::fs::read_to_string(human.join("inbox.jsonl")).expect("the message");
    assert_eq!(written, "use make -j4\n", "one message is one line");

    // The session directory has no human inbox: the writable directory holds the transcript,
    // and the model must not be able to write the other side of the conversation.
    assert!(
        !fixture
            .session_dir(&id)
            .join("human")
            .join("inbox.jsonl")
            .exists(),
        "the human channel must not live in the model-writable session directory"
    );
}

/// A Pod's human channel and stop file are inside the Pod, so pretending to write them on
/// this host would report success and reach nobody.
#[test]
fn k8s_messages_and_stop_are_refused_with_the_reason() {
    let fixture = Fixture::new("k8s-file-channel");
    let fake = FakeKubectl::install(&fixture);
    fake.write_key();
    let server = TestServer::start_with_launcher(&fixture, fake.settings());

    let started = start_session(&server, r#"{"task":"run in a Pod"}"#);
    assert_eq!(started.status, 201, "body: {}", started.body);
    let id = session_id(&started);

    let response = post_json(
        server.addr,
        &format!("/api/sessions/{id}/messages"),
        Some(TOKEN),
        r#"{"text":"are you there"}"#,
    );
    assert_eq!(response.status, 501, "body: {}", response.body);
    let error = response.json()["error"].as_str().unwrap_or_default().to_string();
    assert!(
        error.contains("Kubernetes") && error.contains("inside the Pod"),
        "the refusal must say where the channel is: {error}"
    );

    let response = post(server.addr, &format!("/api/sessions/{id}/stop"), Some(TOKEN));
    assert_eq!(response.status, 501, "body: {}", response.body);
    let error = response.json()["error"].as_str().unwrap_or_default().to_string();
    assert!(
        error.contains("DELETE") && error.contains("Kubernetes"),
        "the refusal must point at the operation that works: {error}"
    );
}

#[test]
fn k8s_start_prefers_an_existing_secret_over_inlining_the_key_file() {
    let fixture = Fixture::new("k8s-secret");
    let fake = FakeKubectl::install(&fixture);
    // Both sources configured: the Secret reference must win, and the key must never be read
    // into the manifest.
    let key = fake.write_key();
    let settings = LauncherSettings {
        provider_key_file: Some(fake.key_file.clone()),
        ..fake.secret_settings("freeorbit-credentials")
    };
    let server = TestServer::start_with_launcher(&fixture, settings);

    let response = start_session(&server, r#"{"task":"tidy the build"}"#);
    assert_eq!(response.status, 201, "body: {}", response.body);
    let manifest = fake.manifest();
    let gateway = container(&manifest, GATEWAY_CONTAINER);
    let entry = env_entry(gateway, "ORBIT_API_KEY").expect("the gateway names the key");
    assert_eq!(
        entry["valueFrom"]["secretKeyRef"]["name"],
        json!("freeorbit-credentials")
    );
    assert_eq!(
        entry["valueFrom"]["secretKeyRef"]["key"],
        json!(KEY_SECRET_FIELD)
    );
    assert!(
        entry["value"].is_null(),
        "no inline value when a Secret is used"
    );
    assert!(
        !manifest.to_string().contains(key),
        "the console must not read the key file when a Secret is configured"
    );
    // The agent still has no key variable at all.
    assert!(env_entry(container(&manifest, "agent"), "ORBIT_API_KEY").is_none());
}

#[tokio::test]
async fn k8s_status_maps_pod_phases_to_the_console_vocabulary() {
    let fixture = Fixture::new("k8s-status");
    let fake = FakeKubectl::install(&fixture);
    fake.write_key();
    let launcher = fake.launcher(&fixture);
    let handle = handle_for_backend("status-check", BACKEND_K8S).expect("a k8s handle");

    fake.write_pod("status-check", "Running", None, true);
    assert_eq!(
        launcher.status(&handle).await.unwrap(),
        SessionStatus::Running
    );

    // Pending is accepted, not unknown: the session has not ended, the image may be pulling.
    fake.write_pod("status-check", "Pending", None, true);
    assert_eq!(
        launcher.status(&handle).await.unwrap(),
        SessionStatus::Running
    );

    fake.write_pod("status-check", "Succeeded", Some(0), true);
    assert_eq!(
        launcher.status(&handle).await.unwrap(),
        SessionStatus::Exited { code: 0 }
    );

    fake.write_pod("status-check", "Failed", Some(1), true);
    assert_eq!(
        launcher.status(&handle).await.unwrap(),
        SessionStatus::Exited { code: 1 }
    );

    // A phase without a container status still ends the session; the fallback is 0/1.
    fake.write_pod("status-check", "Succeeded", None, true);
    assert_eq!(
        launcher.status(&handle).await.unwrap(),
        SessionStatus::Exited { code: 0 }
    );
    fake.write_pod("status-check", "Failed", None, true);
    assert_eq!(
        launcher.status(&handle).await.unwrap(),
        SessionStatus::Exited { code: 1 }
    );

    // A phase this console does not understand is Unknown, never a guess.
    fake.write_pod("status-check", "SomethingNew", None, true);
    assert_eq!(
        launcher.status(&handle).await.unwrap(),
        SessionStatus::Unknown
    );

    // A Pod that is gone is Unknown: there is nothing left to report.
    fake.clear_pod();
    assert_eq!(
        launcher.status(&handle).await.unwrap(),
        SessionStatus::Unknown
    );
}

#[tokio::test]
async fn k8s_status_refuses_a_pod_without_the_console_labels() {
    let fixture = Fixture::new("k8s-status-foreign");
    let fake = FakeKubectl::install(&fixture);
    fake.write_key();
    let launcher = fake.launcher(&fixture);
    let handle = handle_for_backend("someone-elses", BACKEND_K8S).expect("a k8s handle");

    fake.write_pod("someone-elses", "Running", None, false);
    let error = launcher
        .status(&handle)
        .await
        .expect_err("a Pod without the console's labels is not ours to read")
        .to_string();
    assert!(
        error.contains("labels") || error.contains("another controller"),
        "the refusal must say why: {error}"
    );
}

#[tokio::test]
async fn k8s_stop_deletes_the_pod_after_verifying_labels_and_is_idempotent() {
    let fixture = Fixture::new("k8s-stop");
    let fake = FakeKubectl::install(&fixture);
    fake.write_key();
    let launcher = fake.launcher(&fixture);
    let handle = handle_for_backend("stop-check", BACKEND_K8S).expect("a k8s handle");
    let pod = pod_name("stop-check").unwrap();

    fake.write_pod("stop-check", "Running", None, true);
    launcher
        .stop(&handle)
        .await
        .expect("the Pod is ours to stop");

    let gets = fake.calls_with("get");
    let deletes = fake.calls_with("delete");
    assert_eq!(
        gets.len(),
        1,
        "the label check reads the Pod first: {:?}",
        fake.calls()
    );
    assert_eq!(deletes.len(), 1, "{:?}", fake.calls());
    let delete = &deletes[0];
    assert!(delete.has_arg("delete"), "{:?}", delete.args);
    assert!(delete.has_arg("pod"), "{:?}", delete.args);
    assert!(delete.has_arg(&pod), "{:?}", delete.args);
    assert!(delete.has_arg("--grace-period=5"), "{:?}", delete.args);
    assert!(
        gets[0].number < delete.number,
        "labels are verified before the delete: {:?}",
        fake.calls()
    );

    // A Pod already gone is not an error: the caller's outcome already holds.
    fake.clear_pod();
    launcher
        .stop(&handle)
        .await
        .expect("stopping twice is fine");
    assert_eq!(
        fake.calls_with("delete").len(),
        1,
        "no delete for a Pod that does not exist"
    );
}

#[tokio::test]
async fn k8s_stop_refuses_a_pod_without_the_console_labels() {
    let fixture = Fixture::new("k8s-stop-foreign");
    let fake = FakeKubectl::install(&fixture);
    fake.write_key();
    let launcher = fake.launcher(&fixture);
    let handle = handle_for_backend("foreign", BACKEND_K8S).expect("a k8s handle");

    fake.write_pod("foreign", "Running", None, false);
    let error = launcher
        .stop(&handle)
        .await
        .expect_err("a Pod another controller owns must not be deleted")
        .to_string();
    assert!(
        error.contains("labels") || error.contains("another controller"),
        "the refusal must say why: {error}"
    );
    assert!(
        fake.calls_with("delete").is_empty(),
        "a refused stop must not delete anything: {:?}",
        fake.calls()
    );
}

#[test]
fn k8s_delete_route_uses_the_recorded_backend_to_stop_the_pod() {
    let fixture = Fixture::new("k8s-delete");
    let fake = FakeKubectl::install(&fixture);
    fake.write_key();
    let server = TestServer::start_with_launcher(&fixture, fake.settings());

    let started = start_session(&server, r#"{"task":"tidy the build"}"#);
    assert_eq!(started.status, 201, "body: {}", started.body);
    let id = session_id(&started);
    let pod = pod_name(&id).unwrap();
    // The Pod exists in the cluster (the fake answers `get` from this file).
    fake.write_pod(&id, "Running", None, true);

    let response = delete(server.addr, &format!("/api/sessions/{id}"), Some(TOKEN));
    assert_eq!(response.status, 200, "body: {}", response.body);
    assert_eq!(response.json()["backend"], json!(BACKEND_K8S));
    assert_eq!(response.json()["stopped"], json!([pod]));
    let deletes = fake.calls_with("delete");
    assert_eq!(deletes.len(), 1, "{:?}", fake.calls());
    assert!(deletes[0].has_arg(&pod), "{:?}", deletes[0].args);

    // The record survives the stop, as for the local backend.
    assert!(read_launch(fixture.home(), &id).unwrap().is_some());
}

#[test]
fn k8s_launch_failure_writes_no_record() {
    let fixture = Fixture::new("k8s-create-fails");
    let fake = FakeKubectl::install(&fixture);
    fake.write_key();
    fake.set_flag("create-fails");
    let server = TestServer::start_with_launcher(&fixture, fake.settings());

    let response = start_session(&server, r#"{"task":"tidy the build"}"#);
    assert_eq!(response.status, 500, "body: {}", response.body);
    let error = response.json()["error"].as_str().unwrap_or("").to_string();
    assert!(
        error.contains("could not create Pod"),
        "the error must say the create failed: {error}"
    );
    assert!(
        !fixture.home().join(LAUNCHES_FILE).exists(),
        "a failed start must not be recorded as a launch"
    );
    assert_eq!(fake.calls_with("create").len(), 1, "{:?}", fake.calls());
}

#[test]
fn k8s_without_a_kubectl_fails_at_startup_not_at_the_first_launch() {
    let config = config_from(&[
        ("ORBIT_CONSOLE_TOKEN", "t"),
        ("ORBIT_LAUNCHER", "k8s"),
        ("ORBIT_LAUNCHER_CMD", "/nonexistent/kubectl"),
        ("ORBIT_PROVIDER_KEY_FILE", "/nonexistent/provider-key"),
    ]);
    let error = match from_config(&config) {
        Ok(_) => panic!("a k8s launcher without kubectl must not be built"),
        Err(error) => error.to_string(),
    };
    assert!(error.contains("kubectl"), "{error}");
    assert!(error.contains("ORBIT_LAUNCHER_CMD"), "{error}");

    // `AppState::new` is what the binary calls before binding, so startup fails too.
    assert!(orbit_console::AppState::new(config).is_err());

    // And a k8s config with no key source is refused by config parsing already.
    let error = Config::from_source(
        |name| match name {
            "ORBIT_CONSOLE_TOKEN" => Some("t".to_string()),
            "ORBIT_LAUNCHER" => Some("k8s".to_string()),
            _ => None,
        },
        None,
    )
    .err()
    .expect("a key source is required")
    .to_string();
    assert!(error.contains("ORBIT_PROVIDER_KEY_FILE"), "{error}");
    assert!(error.contains("ORBIT_LAUNCHER_KEY_SECRET"), "{error}");
}

#[test]
fn k8s_pod_names_and_labels_are_deterministic_dns_1123_names() {
    // The ordinary id keeps its shape: `freeorbit-<session>`.
    assert_eq!(
        pod_name("1796971891-a37583").unwrap(),
        "freeorbit-1796971891-a37583"
    );
    // Ids the API accepts but DNS does not get a stable lowercase/`-` form.
    assert_eq!(
        pod_name("Nightly_Run 7").unwrap(),
        "freeorbit-nightly-run-7"
    );
    assert_eq!(
        pod_name("Nightly_Run 7").unwrap(),
        pod_name("Nightly_Run 7").unwrap(),
        "the mapping must be deterministic"
    );
    // A long id is capped at the 63-character DNS limit with a stable hash suffix, so two
    // different long ids cannot share a Pod name by truncation alone.
    let long_a = "a".repeat(128);
    let long_b = format!("{}b", "a".repeat(127));
    let name_a = pod_name(&long_a).unwrap();
    let name_b = pod_name(&long_b).unwrap();
    assert!(is_dns1123_label(&name_a), "{name_a}");
    assert!(is_dns1123_label(&name_b), "{name_b}");
    assert_ne!(name_a, name_b, "different ids need different Pod names");
    assert!(session_label_value(&long_a).unwrap().len() <= 63);
    // Invalid ids are refused before a name is built.
    assert!(pod_name("../escape").is_err());
    assert!(pod_name("").is_err());

    // A handle rebuilt for the k8s backend names exactly the one Pod.
    let handle = handle_for_backend("1796971891-a37583", BACKEND_K8S).unwrap();
    assert_eq!(handle.backend, BACKEND_K8S);
    assert_eq!(handle.containers, vec!["freeorbit-1796971891-a37583"]);
    // A backend this console does not know refuses rather than guessing.
    assert!(handle_for_backend("1796971891-a37583", "nomad").is_err());
}
