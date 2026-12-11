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

fn module_source(name: &str) -> PathBuf {
    console_root().join("src").join(name)
}

fn is_module(path: &Path, name: &str) -> bool {
    path.file_name().and_then(|name| name.to_str()) == Some(name)
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("could not read {}: {error}", path.display()))
}

/// The module's production code: everything before its `#[cfg(test)]` block.
///
/// Capabilities are judged on what ships. A unit test may write to a temp directory to set up
/// a case (the retention tests do exactly that), and that must not read as production code
/// gaining the capability the test is about.
fn production(path: &Path) -> String {
    let text = read(path);
    match text.find("#[cfg(test)]") {
        Some(index) => text[..index].to_string(),
        None => text,
    }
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
        let text = production(&file);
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
    let launcher = production(&launcher_source());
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

/// The only session writes are the session crate's append/touch and the console's own
/// append-only records. Nothing here opens a session file for writing, renames or removes
/// state the runtime or the model owns.
///
/// Three modules may write, each for one console-owned file and under its own rule:
///
/// - `launcher.rs` appends the launch record (and writes `<session>/owner` once);
/// - `console_audit.rs` appends the console's action audit — append-only, its own file;
/// - `retention.rs` removes **only** disposable `ephemeral/` entries, never `sessions/`.
#[test]
fn only_the_console_owned_records_may_be_written_and_never_session_state() {
    let forbidden = [
        concat!("fs::", "write"),
        concat!("File::", "create"),
        concat!("Open", "Options"),
        concat!("fs::", "rename"),
        concat!("fs::", "remove"),
    ];
    let exempt = ["launcher.rs", "console_audit.rs", "retention.rs"];
    for file in sources() {
        if exempt.iter().any(|name| is_module(&file, name)) {
            continue;
        }
        let text = production(&file);
        for needle in forbidden {
            assert!(
                !text.contains(needle),
                "{} uses {needle:?}; writing a session is the session crate's append/touch \
                 only, everything else is owned by the runtime or the model, and the console's \
                 own records live in src/launcher.rs, src/console_audit.rs and src/retention.rs",
                file.display()
            );
        }
    }

    let launcher = production(&launcher_source());
    assert!(
        launcher.contains("LAUNCHES_FILE"),
        "the launcher's write must be the launch record"
    );
    assert!(
        launcher.contains("append(true)"),
        "the launch record is append-only; it records launches, it never rewrites history"
    );

    // The action audit is append-only too, and it writes only its own file.
    let audit = production(&module_source("console_audit.rs"));
    assert!(
        audit.contains("CONSOLE_AUDIT_FILE"),
        "the audit module's write must be the console audit file"
    );
    assert!(
        audit.contains("append(true)"),
        "the action audit is append-only; it records actions, it never rewrites history"
    );
    assert!(
        !audit.contains("join(\"sessions\")"),
        "the action audit must not write inside a session directory"
    );

    // Retention removes disposable workspace copies only: it names `ephemeral/` and never
    // builds a path under `sessions/`.
    let retention = production(&module_source("retention.rs"));
    assert!(
        retention.contains("EPHEMERAL_DIR"),
        "retention's target must be the ephemeral root"
    );
    assert!(
        !retention.contains("join(\"sessions\")") && !retention.contains("sessions_root"),
        "retention must not be able to build a path under sessions/"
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
