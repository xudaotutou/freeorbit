//! Guard rails for the promises in ADR 0006 that are easy to break by accident.
//!
//! These are source checks, not behavioural ones: the point is that a future change to the
//! console cannot quietly start reading a provider key, writing around the session crate, or
//! spawning processes outside the one module that is allowed to. Behaviour is covered by
//! `tests/http.rs`, `tests/launcher.rs` and `tests/startup.rs`.
//!
//! One file is deliberately exempt from three of the checks: `src/launcher.rs`. Starting a
//! session *is* spawning a process, reading the key file the gateway needs, and appending the
//! console's own launch record — so those capabilities are concentrated there and each check
//! below asserts that no other module gained them. The launcher is still held to the rules
//! that matter: it may not name any provider key other than the gateway's single environment
//! variable, and it may only append.

use std::path::{Path, PathBuf};

fn console_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// Every `.rs` file under `src/`, so a new module is covered without editing this test.
fn sources() -> Vec<PathBuf> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, out);
            } else if path.extension().and_then(|extension| extension.to_str()) == Some("rs") {
                out.push(path);
            }
        }
    }

    let mut files = Vec::new();
    walk(&console_root().join("src"), &mut files);
    assert!(
        files.len() > 1,
        "the source walk found only {} file(s) to check",
        files.len()
    );
    files
}

/// The one module allowed to hold the capabilities a launcher needs.
fn launcher_source() -> PathBuf {
    console_root().join("src").join("launcher.rs")
}

fn is_launcher(path: &Path) -> bool {
    path.file_name().and_then(|name| name.to_str()) == Some("launcher.rs")
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("could not read {}: {error}", path.display()))
}

/// ADR 0006: the gateway is the only container holding a provider key. The launcher is the
/// only module allowed to name it, and only to hand it to that container.
#[test]
fn only_the_launcher_may_name_the_gateway_key() {
    // The string is assembled so this test file itself is not a false positive if it is ever
    // scanned; only `src/` is scanned, but the habit keeps the intent obvious.
    let forbidden = [
        concat!("ORBIT_", "API_KEY"),
        concat!("OPENAI_", "API_KEY"),
        concat!("ANTHROPIC_", "API_KEY"),
        concat!("api", "_key"),
        concat!("api", "Key"),
    ];
    for file in sources() {
        if is_launcher(&file) {
            continue;
        }
        let text = read(&file);
        for needle in forbidden {
            assert!(
                !text.contains(needle),
                "{} mentions {needle:?}; only the launcher may name a provider credential, \
                 and only to hand it to a session's gateway container (ADR 0006)",
                file.display()
            );
        }
    }

    // Inside the launcher: no provider-specific key names at all, and the one key variable
    // that is named must be the gateway's. The agent's argv must not mention it.
    let launcher = read(&launcher_source());
    for needle in [
        concat!("OPENAI_", "API_KEY"),
        concat!("ANTHROPIC_", "API_KEY"),
        concat!("api", "_key"),
        concat!("api", "Key"),
    ] {
        assert!(
            !launcher.contains(needle),
            "src/launcher.rs mentions {needle:?}; it may only name the gateway's own \
             environment variable, never a provider credential"
        );
    }
    assert!(
        launcher.contains(concat!("ORBIT_", "API_KEY")),
        "the launcher must be the module that hands the gateway its key variable"
    );
    assert!(
        launcher.contains("gateway_arguments"),
        "the key must be assembled into the gateway's arguments, not the agent's"
    );
}

/// The only session writes are the session crate's append/touch and the launcher's own
/// append-only audit file. Nothing here opens a file for writing or renames state the runtime
/// or the model owns.
#[test]
fn only_the_launcher_may_write_and_only_its_own_launch_record() {
    let forbidden = [
        concat!("fs::", "write"),
        concat!("File::", "create"),
        concat!("Open", "Options"),
        concat!("fs::", "rename"),
        concat!("fs::", "remove"),
    ];
    for file in sources() {
        if is_launcher(&file) {
            continue;
        }
        let text = read(&file);
        for needle in forbidden {
            assert!(
                !text.contains(needle),
                "{} uses {needle:?}; writing a session is the session crate's append/touch \
                 only, everything else is owned by the runtime or the model, and the one \
                 console-owned file (the launch record) is written in src/launcher.rs",
                file.display()
            );
        }
    }

    let launcher = read(&launcher_source());
    assert!(
        launcher.contains("LAUNCHES_FILE"),
        "the launcher's write must be the launch record"
    );
    assert!(
        launcher.contains("append(true)"),
        "the launch record is append-only; it records launches, it never rewrites history"
    );
}

/// Starting a session means spawning one process: the operator's container runtime. That is
/// the launcher's job and no one else's, so a stray `Command` anywhere else fails the build.
#[test]
fn only_the_launcher_may_spawn_a_process() {
    let command_needles = [
        concat!("std::process::", "Command"),
        concat!("tokio::process::", "Command"),
    ];
    for file in sources() {
        let text = read(&file);
        if is_launcher(&file) {
            assert!(
                text.contains(concat!("tokio::process::", "Command")),
                "the launcher is the module that runs the container runtime; if it stops \
                 doing so, this exemption must be removed"
            );
            continue;
        }
        for needle in command_needles {
            assert!(
                !text.contains(needle),
                "{} uses {needle:?}; the console starts sessions only through the launcher, \
                 and the API/UI must stay runtime-agnostic (ADR 0006)",
                file.display()
            );
        }
        // No shelling out to a container runtime the long way either.
        for needle in ["docker run", "kubectl exec"] {
            assert!(
                !text.contains(needle),
                "{} uses {needle:?}; the launcher owns every runtime invocation",
                file.display()
            );
        }
    }
}
