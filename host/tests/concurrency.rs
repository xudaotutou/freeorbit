//! Concurrency regression: one process must drive several sessions without head-of-line
//! blocking.
//!
//! The CLI no longer accepts several tasks (one process runs one session), so this test
//! drives the library directly. It exists because a session parked on a slow command must
//! not delay another session — the property the async migration was for.

use std::path::PathBuf;
use std::time::Instant;

/// `ORBIT_HOME` is process-global, so tests that set it must not run at the same time —
/// otherwise one test's temp directory becomes another's session root and the guarantees
/// under test stop meaning anything.
static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn lock_env() -> std::sync::MutexGuard<'static, ()> {
    ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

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
    let _env = lock_env();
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

    let runtime = orbitd::agent_host::Runtime::new(&component(), false).expect("load the component");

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
    let _env = lock_env();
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

/// Read this process's thread count from /proc.
fn thread_count() -> usize {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("Threads:"))
                .and_then(|l| l.split_whitespace().nth(1)?.parse().ok())
        })
        .unwrap_or(0)
}

/// The one thing the async ABI buys that nothing else can: many instances on one bounded
/// thread pool.
///
/// This is the guard for the whole async investment — and the property sub-agents will
/// depend on. The comparison is a control: the same runtime with one instance parked, then
/// with six. If instances ever become thread-per-instance again, the second number grows
/// with the session count and this fails.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn many_sessions_share_one_bounded_thread_pool() {
    let _env = lock_env();
    let work = std::env::temp_dir().join(format!("orbit-pool-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir_all(&work).unwrap();

    let mock = work.join("mock.txt");
    std::fs::write(
        &mock,
        "{\"action\":\"exec\",\"shell\":\"sleep 1\",\"timeout_s\":30}\n\
         {\"action\":\"done\",\"summary\":\"pool finished\"}\n",
    )
    .unwrap();

    std::env::set_var("ORBIT_MOCK", &mock);
    std::env::set_var("ORBIT_HOME", work.join(".orbit"));
    std::env::set_var("ORBIT_WORKDIR", &work);
    std::env::remove_var("ORBIT_MAX_COST");

    let runtime =
        std::sync::Arc::new(orbitd::agent_host::Runtime::new(&component(), false).expect("load the component"));

    // Control: one instance parked on its command.
    let one = {
        let runtime = runtime.clone();
        let handle = tokio::spawn(async move {
            runtime.run("pool one".to_string(), "pool-one".to_string()).await
        });
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        let threads = thread_count();
        assert!(handle.await.expect("one session").is_ok());
        threads
    };

    // Six instances parked at once.
    let started = std::time::Instant::now();
    let mut handles = Vec::new();
    for i in 0..6 {
        let runtime = runtime.clone();
        handles.push(tokio::spawn(async move {
            runtime.run(format!("pool {i}"), format!("pool-{i}")).await
        }));
    }
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    let six = thread_count();
    for handle in handles {
        let result = handle.await.expect("session task");
        assert!(result.is_ok(), "a pooled session failed: {result:?}");
    }
    let wall = started.elapsed();

    assert!(
        wall.as_millis() < 3000,
        "six 1s sessions took {wall:?}; they did not run concurrently"
    );
    assert!(
        six <= one + 4,
        "threads scaled with instances: {one} with one parked, {six} with six"
    );

    let _ = std::fs::remove_dir_all(&work);
}
