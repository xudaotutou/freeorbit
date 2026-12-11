//! Guard rails for the promises in ADR 0006 that are easy to break by accident.
//!
//! These are source checks, not behavioural ones: the point is that a future change to the
//! console cannot quietly start reading a provider key, writing around the session crate, or
//! growing a launcher. Behaviour is covered by `tests/http.rs` and `tests/startup.rs`.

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
    assert!(!files.is_empty(), "the source walk found nothing to check");
    files
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("could not read {}: {error}", path.display()))
}

/// ADR 0006: the console names a Secret; the gateway mounts it. No key, no key plumbing.
#[test]
fn the_console_reads_no_provider_key() {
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
        let text = read(&file);
        for needle in forbidden {
            assert!(
                !text.contains(needle),
                "{} mentions {needle:?}; the console must not read, forward or name a \
                 provider credential (ADR 0006) — the gateway is the only holder",
                file.display()
            );
        }
    }
}

/// The two writes are the session crate's append/touch. Nothing here opens a file for
/// writing or renames state the runtime or the model owns.
#[test]
fn the_console_writes_only_through_the_session_crate() {
    let forbidden = [
        concat!("fs::", "write"),
        concat!("File::", "create"),
        concat!("Open", "Options"),
        concat!("fs::", "rename"),
        concat!("fs::", "remove"),
    ];
    for file in sources() {
        let text = read(&file);
        for needle in forbidden {
            assert!(
                !text.contains(needle),
                "{} uses {needle:?}; writing a session is the session crate's append/touch \
                 only, and everything else is owned by the runtime or the model",
                file.display()
            );
        }
    }
}

/// The launcher is a later task. Until it exists, the console must not start, stop or exec
/// into an agent container: that is the boundary ADR 0006 refuses to cross.
#[test]
fn the_console_launches_nothing_yet() {
    let forbidden = [
        concat!("std::process::", "Command"),
        concat!("tokio::process::", "Command"),
        concat!("docker ", "run"),
        concat!("kubectl ", "exec"),
    ];
    for file in sources() {
        let text = read(&file);
        for needle in forbidden {
            assert!(
                !text.contains(needle),
                "{} uses {needle:?}; the console is a control plane, not a launcher yet \
                 (ADR 0006 lists the Launcher as later work)",
                file.display()
            );
        }
    }
}
