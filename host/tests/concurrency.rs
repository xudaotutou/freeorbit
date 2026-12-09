//! Concurrency regression: one process must drive several sessions without head-of-line
//! blocking.
//!
//! The CLI no longer accepts several tasks (one process runs one session), so this test
//! drives the library directly. It exists because a session parked on a slow command must
//! not delay another session — the property the async migration was for.

use std::path::PathBuf;
use std::time::Instant;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..")
}

fn component() -> PathBuf {
    std::env::var_os("ORBIT_AGENT_COMPONENT")
        .map(PathBuf::from)
        .unwrap_or_else(|| repo_root().join("dist/orbit-agent.component.wasm"))
}

/// Two sessions, each waiting 1.5 s on a command. Serial would take >3 s.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_sessions_overlap_instead_of_queueing() {
    let work = std::env::temp_dir().join(format!("orbit-conc-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir_all(&work).unwrap();

    let mock = work.join("mock.txt");
    std::fs::write(
        &mock,
        "{\"action\":\"exec\",\"shell\":\"sleep 1.5; echo done\",\"timeout_s\":30}\n\
         {\"action\":\"done\",\"summary\":\"session finished\"}\n",
    )
    .unwrap();

    std::env::set_var("ORBIT_MOCK", &mock);
    std::env::set_var("ORBIT_HOME", work.join(".orbit"));
    std::env::set_var("ORBIT_WORKDIR", &work);
    std::env::remove_var("ORBIT_MAX_COST");

    let runtime = orbitd::agent_host::Runtime::new(&component()).expect("load the component");

    let started = Instant::now();
    let (a, b) = tokio::join!(
        runtime.run("task A".to_string(), "conc-a".to_string()),
        runtime.run("task B".to_string(), "conc-b".to_string()),
    );
    let wall = started.elapsed();

    assert!(a.is_ok(), "session A failed: {a:?}");
    assert!(b.is_ok(), "session B failed: {b:?}");
    assert!(
        wall.as_millis() < 2600,
        "the sessions queued instead of overlapping: {wall:?} for two 1.5 s sessions"
    );

    // Both sessions really ran and left their own transcript.
    for id in ["conc-a", "conc-b"] {
        let dir = orbitd::sessions::session_dir(id);
        assert!(
            dir.join("transcript.json").is_file(),
            "session {id} left no transcript at {}",
            dir.display()
        );
    }
    let _ = std::fs::remove_dir_all(&work);
}

/// A session lock refuses a second owner, which is what kept two processes from silently
/// overwriting one transcript.
#[test]
fn a_session_has_one_owner() {
    let work = std::env::temp_dir().join(format!("orbit-lock-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir_all(&work).unwrap();
    std::env::set_var("ORBIT_HOME", work.join(".orbit"));

    let first = orbitd::sessions::SessionLock::acquire("locked").expect("first lock");
    let second = orbitd::sessions::SessionLock::acquire("locked");
    assert!(second.is_err(), "a second owner was allowed on one session");
    drop(first);
    let third = orbitd::sessions::SessionLock::acquire("locked");
    assert!(third.is_ok(), "the lock was not released when its owner dropped");
    let _ = std::fs::remove_dir_all(&work);
}
