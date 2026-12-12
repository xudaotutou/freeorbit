//! The HTTP contract, exercised over a real socket against the real router.
//!
//! These tests are the acceptance criteria of the console API: the documented JSON, the two
//! writes, bearer auth on everything but the health probe, and ids that cannot walk out of
//! the sessions root. Each one starts its own fixture and its own server on an ephemeral
//! port, so they can run in parallel.

mod common;

use common::{post, post_json, request, Fixture, TestServer, TOKEN};
use serde_json::json;

/// The six transcript events followed by the four ledger events, as the session crate merges
/// them: the transcript first in its own order, then the ledger in its own order.
const KINDS: [&str; 10] = [
    "system", "tool", "model", "tool", "human", "status", "task", "done", "task", "done",
];

// --- auth ---------------------------------------------------------------------------------

#[test]
fn health_and_the_page_shell_are_the_public_routes() {
    let fixture = Fixture::new("health");
    let server = TestServer::start(&fixture);

    let response = common::get(server.addr, "/api/health", None);
    assert_eq!(response.status, 200);
    assert_eq!(response.json(), json!({ "ok": true }));
    assert_eq!(
        response.header("content-type"),
        Some("application/json"),
        "the health probe is JSON like the rest of the API"
    );

    // A wrong token is irrelevant here; the probe is public.
    let response = common::get(server.addr, "/api/health", Some("not-the-token"));
    assert_eq!(response.status, 200);
    assert_eq!(response.json(), json!({ "ok": true }));

    // The page shell is public too, and for a reason: a browser cannot load a page that
    // demands a header before it has any code to send one. The shell is the same bytes for
    // every viewer and carries no session data; all data stays behind the token.
    for path in ["/", "/app.js"] {
        let response = common::get(server.addr, path, None);
        assert!(
            response.status == 200 || response.status == 404,
            "GET {path} must be reachable without a token (got {})",
            response.status
        );
        assert_ne!(
            response.status, 401,
            "GET {path} must not demand a token: a browser needs the shell to bootstrap"
        );
    }
}

#[test]
fn every_route_but_health_refuses_a_missing_token() {
    let fixture = Fixture::new("auth-none");
    fixture.write_session("demo", "");
    let server = TestServer::start(&fixture);

    for path in [
        "/api/sessions",
        "/api/sessions/demo",
        "/api/sessions/demo/events",
        "/api/sessions/demo/events?since=0",
        // An unknown API path must also refuse *before* answering 404, or the difference
        // between 401 and 404 enumerates the routes that exist.
        "/api/unknown",
    ] {
        let response = common::get(server.addr, path, None);
        assert_eq!(
            response.status, 401,
            "GET {path} must not answer without a token"
        );
        assert_eq!(
            response.json()["error"],
            json!("missing or invalid bearer token"),
            "the 401 has one JSON shape"
        );
        assert_eq!(
            response.header("www-authenticate"),
            Some("Bearer"),
            "a 401 must carry the HTTP challenge"
        );
    }

    for (path, body) in [
        ("/api/sessions/demo/messages", r#"{"text":"hello"}"#),
        ("/api/sessions/demo/stop", "{}"),
    ] {
        let response = post_json(server.addr, path, None, body);
        assert_eq!(
            response.status, 401,
            "POST {path} must not answer without a token"
        );
    }
}

#[test]
fn every_route_but_health_refuses_a_wrong_token() {
    let fixture = Fixture::new("auth-wrong");
    fixture.write_session("demo", "");
    let server = TestServer::start(&fixture);

    for token in [
        "wrong",
        "test-token-2f8c1d7a-but-longer",
        "test-token-2f8c1d7", // one character short: a prefix must not pass
        "",
    ] {
        let response = common::get(server.addr, "/api/sessions", Some(token));
        assert_eq!(response.status, 401, "token {token:?} must be refused");
    }

    // The real token is accepted, so the refusals above are the comparison working.
    let response = common::get(server.addr, "/api/sessions", Some(TOKEN));
    assert_eq!(response.status, 200);
}

#[test]
fn unknown_api_paths_are_json_404s() {
    let fixture = Fixture::new("api-404");
    let server = TestServer::start(&fixture);

    // An unknown endpoint under /api is an API-shaped 404, not a static-file 404.
    let response = common::get(server.addr, "/api/nope", Some(TOKEN));
    assert_eq!(response.status, 404);
    assert_eq!(response.json(), json!({ "error": "no such endpoint" }));

    // Authentication still comes first: an unauthenticated caller cannot enumerate paths.
    let response = common::get(server.addr, "/api/nope", None);
    assert_eq!(response.status, 401);
}

// --- reads --------------------------------------------------------------------------------

#[test]
fn the_session_list_is_the_documented_array() {
    let fixture = Fixture::new("list");
    // The standard session starts at epoch:200, so it sorts first.
    fixture.write_session("probe", "");
    fixture.write(
        "bench",
        "meta.json",
        r#"{"session":"bench","task":"benchmark it","turns":7,"cost_usd":0.5,"status":"done","started":"epoch:100"}"#,
    );
    // A directory without meta.json is not a session and must not appear.
    fixture.session_dir("not-yet");
    // A meta.json without a session id is not one either.
    fixture.write("nameless", "meta.json", r#"{"turns":3}"#);

    let server = TestServer::start(&fixture);
    let response = common::get(server.addr, "/api/sessions", Some(TOKEN));
    assert_eq!(response.status, 200);
    assert_eq!(response.header("content-type"), Some("application/json"));

    let sessions = response.json();
    let rows = sessions.as_array().expect("the list is a JSON array");
    assert_eq!(
        rows.len(),
        2,
        "only directories with a session id are sessions"
    );
    assert_eq!(
        rows[0],
        json!({
            "session": "probe",
            "status": "running",
            "turns": 3,
            "cost_usd": 0.25,
            "task": "tidy the build",
            // Written by the fixture, not started by the console: no owner. The administrator
            // token mode sees it; a non-administrator would not.
            "owner": null,
        }),
        "the newest session comes first and carries exactly the documented fields"
    );
    assert_eq!(rows[1]["session"], json!("bench"));
    assert_eq!(rows[1]["status"], json!("done"));

    // The field set is closed: no extra keys from the crate leak into the API's shape.
    let mut keys: Vec<&str> = rows[0]
        .as_object()
        .expect("a row is an object")
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        ["cost_usd", "owner", "session", "status", "task", "turns"]
    );
}

#[test]
fn a_session_detail_is_its_meta_plus_the_summary() {
    let fixture = Fixture::new("detail");
    fixture.write(
        "demo",
        "meta.json",
        r#"{"session":"demo","task":"tidy the build","turns":5,"in_tokens":100,"out_tokens":20,"cached_tokens":7,"cost_usd":0.125,"status":"done","started":"epoch:200","finished":"epoch:300","summary":"all clean"}"#,
    );

    let server = TestServer::start(&fixture);
    let response = common::get(server.addr, "/api/sessions/demo", Some(TOKEN));
    assert_eq!(response.status, 200);
    assert_eq!(
        response.json(),
        json!({
            "session": "demo",
            "task": "tidy the build",
            "status": "done",
            "turns": 5,
            "in_tokens": 100,
            "out_tokens": 20,
            "cached_tokens": 7,
            "cost_usd": 0.125,
            "started": "epoch:200",
            "finished": "epoch:300",
            "summary": "all clean",
            "running": false,
            "owner": null,
            "harness": null,
            "component_sha256": null,
            "subtasks": [],
        })
    );

    // A session directory that does not exist is a 404 with the API's JSON error shape.
    let response = common::get(server.addr, "/api/sessions/nope", Some(TOKEN));
    assert_eq!(response.status, 404);
    assert_eq!(
        response.json()["error"],
        json!("no session with id \"nope\"")
    );
}

#[test]
fn a_detail_names_the_loop_and_the_subtasks_it_delegated() {
    // The record says which harness ran the session and which bytes that was; the ledger says
    // which loop ran each delegated subtask. Between them, "how was this approached" is
    // answerable from the API without reading the transcript.
    let fixture = Fixture::new("harness-detail");
    fixture.write(
        "loops",
        "meta.json",
        r#"{"session":"loops","task":"split the work","turns":4,"cost_usd":0.002,"status":"done","started":"epoch:400","harness":"minimal","component_sha256":"abc123"}"#,
    );
    fixture.write(
        "loops",
        "log/tasks/index.jsonl",
        concat!(
            r#"{"id":1,"event":"start","kind":"agent","at":"agents/agent-1","harness":"plan"}"#,
            "\n",
            r#"{"id":1,"event":"end","kind":"agent","at":"agents/agent-1","state":"done","output":"planned it"}"#,
            "\n",
            r#"{"id":2,"event":"start","kind":"shell","at":"log/tasks/2.out"}"#,
            "\n",
            r#"{"id":2,"event":"end","kind":"shell","at":"log/tasks/2.out","state":"done","output":"log/tasks/2.out","exit":0}"#,
            "\n",
        ),
    );

    let server = TestServer::start(&fixture);
    let response = common::get(server.addr, "/api/sessions/loops", Some(TOKEN));
    assert_eq!(response.status, 200);
    let body = response.json();
    assert_eq!(body["harness"], json!("minimal"));
    assert_eq!(body["component_sha256"], json!("abc123"));
    let subtasks = body["subtasks"].as_array().expect("subtasks is an array");
    assert_eq!(subtasks.len(), 2, "one row per task, start merged with end");
    assert_eq!(subtasks[0]["kind"], json!("agent"));
    assert_eq!(subtasks[0]["harness"], json!("plan"));
    assert_eq!(subtasks[0]["state"], json!("done"));
    assert_eq!(subtasks[1]["kind"], json!("shell"));
    assert_eq!(subtasks[1]["harness"], json!(null));
}

#[test]
fn events_are_the_merged_timeline_and_page_by_absolute_seq() {
    let fixture = Fixture::new("events");
    fixture.write_session("demo", "");
    let server = TestServer::start(&fixture);

    let response = common::get(server.addr, "/api/sessions/demo/events", Some(TOKEN));
    assert_eq!(response.status, 200);
    let events = response.json();
    let events = events.as_array().expect("the timeline is a JSON array");
    assert_eq!(
        events.len(),
        10,
        "six transcript events and four ledger events"
    );

    let kinds: Vec<&str> = events
        .iter()
        .map(|event| event["kind"].as_str().expect("kind is a string"))
        .collect();
    assert_eq!(kinds, KINDS, "the transcript first, then the task ledger");

    for (expected, event) in events.iter().enumerate() {
        assert_eq!(
            event["seq"],
            json!(expected),
            "seq is absolute and starts at 0"
        );
        assert!(
            event["detail"].is_string(),
            "every event carries readable detail"
        );
    }
    // The guest's `[human] ` transport prefix is not part of the message a person reads.
    assert_eq!(events[4]["detail"], json!("use make -j4"));
    assert_eq!(events[4]["kind"], json!("human"));
    // Neither source records a timestamp here, so `at` is omitted rather than null.
    assert!(
        events.iter().all(|event| event.get("at").is_none()),
        "an event without a recorded time has no `at` field"
    );

    // since is the last seq already seen: absolute seq, no renumbering, exact page.
    let response = common::get(
        server.addr,
        "/api/sessions/demo/events?since=4",
        Some(TOKEN),
    );
    assert_eq!(response.status, 200);
    let page = response.json();
    let page = page.as_array().unwrap();
    assert_eq!(page.len(), 5);
    assert_eq!(
        page.iter()
            .map(|event| event["seq"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        vec![5, 6, 7, 8, 9]
    );

    // Everything already seen is an empty page, not an error and not the full list.
    let response = common::get(
        server.addr,
        "/api/sessions/demo/events?since=9",
        Some(TOKEN),
    );
    assert_eq!(response.status, 200);
    assert_eq!(response.json(), json!([]));

    // A malformed cursor is refused instead of silently meaning "from the beginning".
    let response = common::get(
        server.addr,
        "/api/sessions/demo/events?since=later",
        Some(TOKEN),
    );
    assert_eq!(response.status, 400);
    assert!(
        response.json()["error"].as_str().unwrap().contains("since"),
        "the error names the parameter"
    );
}

// --- writes -------------------------------------------------------------------------------

#[test]
fn a_message_is_appended_to_the_human_inbox_and_nothing_else() {
    let fixture = Fixture::new("message");
    fixture.write_session("demo", "");
    let transcript_before =
        std::fs::read_to_string(fixture.session_dir("demo").join("transcript.json")).unwrap();
    let server = TestServer::start(&fixture);

    let response = post_json(
        server.addr,
        "/api/sessions/demo/messages",
        Some(TOKEN),
        r#"{"text":"please run the tests"}"#,
    );
    assert_eq!(response.status, 200);
    assert_eq!(response.json(), json!({ "ok": true }));

    let response = post_json(
        server.addr,
        "/api/sessions/demo/messages",
        Some(TOKEN),
        r#"{"text":"and then stop"}"#,
    );
    assert_eq!(response.status, 200);

    let inbox = fixture
        .session_dir("demo")
        .join("human")
        .join("inbox.jsonl");
    assert_eq!(
        std::fs::read_to_string(&inbox).unwrap(),
        "please run the tests\nand then stop\n",
        "one message per line, appended in order, at human/inbox.jsonl"
    );

    // The writes are append-only and the transcript is never touched.
    assert!(
        !fixture.session_dir("demo").join("inbox.jsonl").exists(),
        "the legacy location is not written"
    );
    assert_eq!(
        std::fs::read_to_string(fixture.session_dir("demo").join("transcript.json")).unwrap(),
        transcript_before,
        "the console must not rewrite the model's transcript"
    );
}

#[test]
fn malformed_messages_are_refused_before_any_write() {
    let fixture = Fixture::new("message-bad");
    fixture.write_session("demo", "");
    let server = TestServer::start(&fixture);

    for body in [
        r#"{"text":""}"#,
        r#"{"text":"   "}"#,
        r#"{"text":"two\nlines"}"#,
        r#"{}"#,
        "this is not JSON",
    ] {
        let response = post_json(
            server.addr,
            "/api/sessions/demo/messages",
            Some(TOKEN),
            body,
        );
        assert_eq!(response.status, 400, "body {body:?} must be a 400");
        assert!(
            response.json()["error"].is_string(),
            "errors are JSON, so the UI can show them"
        );
    }

    // None of the refused bodies reached the inbox.
    let inbox = fixture
        .session_dir("demo")
        .join("human")
        .join("inbox.jsonl");
    assert!(!inbox.exists(), "a refused message writes nothing");

    // A valid body for a session that does not exist is a 404, still without a write.
    let response = post_json(
        server.addr,
        "/api/sessions/nope/messages",
        Some(TOKEN),
        r#"{"text":"hello"}"#,
    );
    assert_eq!(response.status, 404);
    assert!(!inbox.exists());
}

#[test]
fn stop_touches_the_stop_file_and_nothing_else() {
    let fixture = Fixture::new("stop");
    fixture.write_session("demo", "");
    let server = TestServer::start(&fixture);

    let response = post(server.addr, "/api/sessions/demo/stop", Some(TOKEN));
    assert_eq!(response.status, 200);
    assert_eq!(response.json(), json!({ "ok": true }));

    let stop = fixture.session_dir("demo").join("stop");
    assert!(stop.is_file(), "the host watches for this file");
    // Touching twice is allowed: the host removes the file when it acts on it.
    assert_eq!(
        post(server.addr, "/api/sessions/demo/stop", Some(TOKEN)).status,
        200
    );

    // The transcript is the model's working memory; a stop request does not edit it.
    assert!(
        std::fs::read_to_string(fixture.session_dir("demo").join("transcript.json"))
            .unwrap()
            .contains("you are an agent")
    );
}

// --- ids and traversal --------------------------------------------------------------------

#[test]
fn malformed_session_ids_are_refused() {
    let fixture = Fixture::new("ids-bad");
    fixture.write_session("demo", "");
    // A directory outside `sessions/` (but inside `$LIMES_HOME`), reachable only by
    // traversal, holding a sentinel: if a request ever escapes the root, this text shows up
    // in the response.
    let evil = fixture.home().join("outside").join("evil");
    std::fs::create_dir_all(&evil).expect("create the traversal target");
    std::fs::write(
        evil.join("transcript.json"),
        r#"[{"role":"assistant","content":"TOP-SECRET-SENTINEL"}]"#,
    )
    .expect("plant the traversal sentinel");

    let server = TestServer::start(&fixture);

    // Each path is sent exactly as written: no client-side normalization, so the server is
    // the thing deciding. A refusal is a 400 (decoded and rejected) or a 404 (no route
    // matched) — never a 200, and never the sentinel.
    let paths = [
        "/api/sessions/..%2f..%2fetc/events",
        "/api/sessions/..%2F..%2Foutside%2Fevil/events",
        "/api/sessions/..%2Foutside%2Fevil",
        "/api/sessions/%2e%2e/events",
        "/api/sessions/../outside/evil/events",
        "/api/sessions/..",
        "/api/sessions//events",
        "/api/sessions/",
        "/api/sessions/demo%2Fevents/events",
        "/api/sessions/%00/events",
    ];
    for path in paths {
        let response = request(server.addr, "GET", path, Some(TOKEN), None);
        assert!(
            response.status == 400 || response.status == 404,
            "GET {path} must be refused with 400 or 404, got {} {}",
            response.status,
            response.body
        );
        assert!(
            !response.body.contains("TOP-SECRET-SENTINEL"),
            "GET {path} must never read outside the sessions root"
        );
    }

    // The same is true of the write endpoints, which resolve ids through the same check.
    for (path, body) in [
        ("/api/sessions/..%2f..%2fetc/messages", r#"{"text":"hi"}"#),
        ("/api/sessions/..%2f..%2fetc/stop", "{}"),
    ] {
        let response = post_json(server.addr, path, Some(TOKEN), body);
        assert!(
            response.status == 400 || response.status == 404,
            "POST {path} must be refused, got {}",
            response.status
        );
    }

    // A real session still works: the checks above did not reject everything.
    let response = common::get(server.addr, "/api/sessions/demo", Some(TOKEN));
    assert_eq!(response.status, 200);
}

// --- static files -------------------------------------------------------------------------

#[test]
fn the_built_ui_is_served_when_it_exists() {
    let fixture = Fixture::new("ui");
    let server = TestServer::start_with_ui(&fixture);

    // No token: the shell is what a browser loads first.
    let response = common::get(server.addr, "/", None);
    assert_eq!(response.status, 200);
    assert_eq!(
        response.header("content-type"),
        Some("text/html; charset=utf-8")
    );
    assert!(response.body.contains("<!DOCTYPE html>"));
    assert_eq!(response.header("x-content-type-options"), Some("nosniff"));

    let response = common::get(server.addr, "/app.js", None);
    assert_eq!(response.status, 200);
    assert_eq!(
        response.header("content-type"),
        Some("text/javascript; charset=utf-8")
    );
    assert!(response.body.contains("luna console module"));

    let response = common::get(server.addr, "/missing.js", Some(TOKEN));
    assert_eq!(response.status, 404);

    // The shell is public (a browser needs it before it can send a token); the API is not.
    assert_eq!(common::get(server.addr, "/", None).status, 200);
    assert_eq!(common::get(server.addr, "/api/sessions", None).status, 401);
}

#[test]
fn a_missing_ui_build_says_how_to_build_it_in_one_line() {
    let fixture = Fixture::new("no-ui");
    let server = TestServer::start(&fixture);

    let response = common::get(server.addr, "/", Some(TOKEN));
    assert_eq!(response.status, 200, "the API is still useful without a UI");
    assert_eq!(
        response.header("content-type"),
        Some("text/plain; charset=utf-8")
    );
    assert!(
        response.body.contains("make ui"),
        "it says how to build the UI"
    );
    assert_eq!(
        response.body.lines().count(),
        1,
        "the note is one line: {}",
        response.body
    );

    // An asset that cannot exist is a 404, not the one-line note.
    assert_eq!(common::get(server.addr, "/app.js", Some(TOKEN)).status, 404);
}

#[test]
fn static_paths_cannot_escape_the_ui_directory() {
    let fixture = Fixture::new("ui-traversal");
    let server = TestServer::start_with_ui(&fixture);

    let paths = [
        "/../Cargo.toml",
        "/%2e%2e/Cargo.toml",
        "/..%2fCargo.toml",
        "/assets/../../Cargo.toml",
        "/.env",
        "//etc/passwd",
        "/%2e%2e%2f%2e%2e%2fetc%2fpasswd",
    ];
    for path in paths {
        let response = common::get(server.addr, path, Some(TOKEN));
        assert!(
            response.status == 400 || response.status == 404,
            "GET {path} must be refused, got {}",
            response.status
        );
        assert!(
            !response.body.contains("[package]"),
            "GET {path} must not read the repository root"
        );
    }
}
