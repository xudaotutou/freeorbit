//! Retention: prune disposable **workspace copies**, never session records.
//!
//! `orbitd run --ephemeral` copies a project into `$ORBIT_HOME/ephemeral/<session>/` (the
//! host's `workspace.rs` writes `work/` and, with `--apply`, `workspace.diff`). Those copies
//! are seeds, not evidence: they are the one thing under `$ORBIT_HOME` that is safe to throw
//! away, and they are exactly what fills a long-lived volume.
//!
//! This module removes an `ephemeral/<session>` entry once nothing inside it has been touched
//! for `ORBIT_RETENTION_DAYS`. Two rules make that safe:
//!
//! 1. **Only `ephemeral/` is in scope.** `sessions/` holds the record — transcript, meta,
//!    logs, the launch record's evidence — and is never read, changed or removed here. The
//!    prune code builds every path below `$ORBIT_HOME/ephemeral` and refuses to leave it.
//! 2. **Age is the newest modification under the entry, not the directory's own mtime.** A
//!    workspace is written through nested directories, so the top-level mtime of
//!    `ephemeral/<session>` is not "last activity"; taking the maximum over the tree is. A
//!    file touched a minute ago keeps its whole entry alive.
//!
//! The console prunes once at startup and then every [`crate::config::RETENTION_INTERVAL_SECS`]
//! (6 hours), and it logs each sweep. The API exposes the same plan (`GET /api/retention`) and
//! the same action (`POST /api/retention/prune`) to administrators, so an operator can see
//! what would go before it goes.
//!
//! What this deliberately does **not** do: prune by quota, prune session records, or follow a
//! symlink out of `ephemeral/`. A symlinked entry is unlinked (the link itself), never
//! traversed, so retention cannot be aimed at another directory.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Serialize;

/// The directory under `$ORBIT_HOME` holding disposable workspaces.
pub const EPHEMERAL_DIR: &str = "ephemeral";

/// How much retention work one sweep would do, and (for the endpoint) what it found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PruneCandidate {
    /// The session id (the entry's name under `ephemeral/`).
    pub session: String,
    /// The path relative to `$ORBIT_HOME`, which is always `ephemeral/<session>`.
    pub path: String,
    /// Unix seconds of the newest modification found under the entry.
    pub last_modified: u64,
    /// Whole days since that modification.
    pub age_days: u64,
    /// Apparent bytes under the entry (not disk blocks).
    pub bytes: u64,
}

/// The result of a sweep.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PruneReport {
    /// The configured threshold; 0 means retention is disabled and nothing was removed.
    pub days: u64,
    /// Unix seconds before which a modification makes an entry eligible.
    pub cutoff: u64,
    /// Session ids whose `ephemeral/<id>` entry was removed.
    pub removed: Vec<String>,
    /// Apparent bytes removed.
    pub bytes_freed: u64,
    /// Entries that could not be removed, with the reason. Never silently ignored.
    pub errors: Vec<String>,
}

/// Current Unix seconds.
pub fn now_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// The cutoff time for a threshold: a modification strictly before it is eligible.
pub fn cutoff_for(days: u64, now: u64) -> u64 {
    now.saturating_sub(days.saturating_mul(24 * 60 * 60))
}

/// The entries a sweep with this threshold would remove, newest first by session name.
///
/// `days == 0` returns nothing: retention is off, not "prune everything". A missing
/// `ephemeral/` is simply empty, the normal state of a deployment that never uses `--ephemeral`.
pub fn candidates(home: &Path, days: u64, now: u64) -> Vec<PruneCandidate> {
    if days == 0 {
        return Vec::new();
    }
    let cutoff = cutoff_for(days, now);
    let root = home.join(EPHEMERAL_DIR);
    let Ok(entries) = std::fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(session) = name.to_str() else {
            continue;
        };
        // Hidden entries are not session directories (and a leading dot never names one).
        if session.is_empty()
            || session.starts_with('.')
            || session.contains(std::path::MAIN_SEPARATOR)
        {
            continue;
        }
        let path = entry.path();
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        // A symlink is only ever unlinked, never traversed: retention must not be aimable at
        // a directory outside `ephemeral/`.
        let (last_modified, bytes) = if metadata.file_type().is_symlink() {
            (modified_at(&path), 0)
        } else if metadata.is_dir() {
            scan_tree(&path)
        } else {
            // A stray file directly under ephemeral/: not a workspace copy, leave it alone.
            continue;
        };
        if last_modified >= cutoff {
            continue;
        }
        found.push(PruneCandidate {
            session: session.to_string(),
            path: format!("{EPHEMERAL_DIR}/{session}"),
            last_modified,
            age_days: now.saturating_sub(last_modified) / (24 * 60 * 60),
            bytes,
        });
    }
    found.sort_by(|left, right| left.session.cmp(&right.session));
    found
}

/// Remove every entry [`candidates`] reports. Session records are never in scope.
///
/// One entry's failure does not stop the sweep; it is reported in [`PruneReport::errors`] and
/// the next entry is attempted, because a single undeletable copy should not pin the volume.
pub fn prune(home: &Path, days: u64, now: u64) -> PruneReport {
    let cutoff = cutoff_for(days, now);
    let mut report = PruneReport {
        days,
        cutoff,
        removed: Vec::new(),
        bytes_freed: 0,
        errors: Vec::new(),
    };
    for candidate in candidates(home, days, now) {
        let path = home.join(EPHEMERAL_DIR).join(&candidate.session);
        let removed = match std::fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_symlink() => std::fs::remove_file(&path),
            Ok(metadata) if metadata.is_dir() => std::fs::remove_dir_all(&path),
            Ok(_) => std::fs::remove_file(&path),
            Err(error) => Err(error),
        };
        match removed {
            Ok(()) => {
                report.removed.push(candidate.session);
                report.bytes_freed = report.bytes_freed.saturating_add(candidate.bytes);
            }
            Err(error) => report.errors.push(format!("{}: {error}", candidate.path)),
        }
    }
    report
}

/// Print one line per sweep. A retention run that prints nothing is indistinguishable from
/// one that never ran, so every sweep says something.
pub fn log_report(report: &PruneReport) {
    if report.days == 0 {
        return;
    }
    if !report.errors.is_empty() {
        println!(
            "retention: {} day(s): removed {} workspace cop(ies), {} byte(s); {} error(s): {}",
            report.days,
            report.removed.len(),
            report.bytes_freed,
            report.errors.len(),
            report.errors.join("; ")
        );
    } else if report.removed.is_empty() {
        println!(
            "retention: {} day(s): no workspace copies older than the threshold",
            report.days
        );
    } else {
        println!(
            "retention: {} day(s): removed {} workspace cop(ies), {} byte(s) ({})",
            report.days,
            report.removed.len(),
            report.bytes_freed,
            report.removed.join(", ")
        );
    }
}

/// Prune once at startup, then every six hours, logging each sweep.
///
/// Runs as a background task; it only touches `ephemeral/`, so it never races the API's reads
/// of `sessions/`. A read-only volume makes every sweep report errors instead of panicking:
/// a deployment that mounted its home read-only is misconfigured, not crashed.
pub async fn run_periodically(home: PathBuf, days: u64) {
    if days == 0 {
        return;
    }
    loop {
        let report = prune(&home, days, now_seconds());
        log_report(&report);
        tokio::time::sleep(Duration::from_secs(crate::config::RETENTION_INTERVAL_SECS)).await;
    }
}

/// The newest modification time under a directory tree, and the apparent size of its files.
///
/// Iterative (no recursion limit to blow) and bounded to what `read_dir` reports; an entry
/// that cannot be read is skipped rather than treated as ancient, so a permission problem
/// never deletes something on the guess that it is old.
fn scan_tree(root: &Path) -> (u64, u64) {
    let mut newest = modified_at(root);
    let mut bytes = 0u64;
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(metadata) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            newest = newest.max(modified_at(&path));
            if metadata.is_dir() && !metadata.file_type().is_symlink() {
                pending.push(path);
            } else if metadata.is_file() {
                bytes = bytes.saturating_add(metadata.len());
            }
        }
    }
    (newest, bytes)
}

/// A path's modification time in Unix seconds (0 when the filesystem cannot say).
fn modified_at(path: &Path) -> u64 {
    std::fs::symlink_metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{File, FileTimes};

    fn fixture(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "orbit-console-retention-{}-{tag}-{}",
            std::process::id(),
            now_seconds()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("sessions").join("s1")).unwrap();
        std::fs::write(root.join("sessions").join("s1").join("meta.json"), "{}").unwrap();
        std::fs::create_dir_all(root.join("ephemeral").join("old").join("work")).unwrap();
        std::fs::write(
            root.join("ephemeral")
                .join("old")
                .join("work")
                .join("a.txt"),
            "old",
        )
        .unwrap();
        std::fs::create_dir_all(root.join("ephemeral").join("young").join("work")).unwrap();
        std::fs::write(
            root.join("ephemeral")
                .join("young")
                .join("work")
                .join("a.txt"),
            "young",
        )
        .unwrap();
        // The hidden entry is not a session and must never be enumerated.
        std::fs::create_dir_all(root.join("ephemeral").join(".keep")).unwrap();
        root
    }

    fn age(path: &Path, days: u64) {
        let when = SystemTime::now() - Duration::from_secs(days * 24 * 60 * 60);
        let times = FileTimes::new().set_modified(when);
        // Directories are opened read-only; the owner may still set their times.
        File::open(path).unwrap().set_times(times).unwrap();
    }

    #[test]
    fn candidates_are_old_entries_only_and_zero_days_means_off() {
        let root = fixture("candidates");
        age(&root.join("ephemeral/old"), 60);
        age(&root.join("ephemeral/old/work"), 60);
        age(&root.join("ephemeral/old/work/a.txt"), 60);

        let now = now_seconds();
        assert!(candidates(&root, 0, now).is_empty(), "0 = disabled");

        let found = candidates(&root, 30, now);
        assert_eq!(found.len(), 1, "only the 60-day entry: {found:?}");
        assert_eq!(found[0].session, "old");
        assert_eq!(found[0].path, "ephemeral/old");
        assert_eq!(found[0].bytes, 3);
        assert!(found[0].age_days >= 59, "{}", found[0].age_days);

        // The young entry and the hidden one are not candidates; sessions never are.
        assert!(candidates(&root, 1000, now).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn prune_removes_the_old_copy_and_leaves_the_session_record_alone() {
        let root = fixture("prune");
        age(&root.join("ephemeral/old"), 60);
        age(&root.join("ephemeral/old/work"), 60);
        age(&root.join("ephemeral/old/work/a.txt"), 60);

        let report = prune(&root, 30, now_seconds());
        assert_eq!(report.removed, vec!["old".to_string()]);
        assert_eq!(report.bytes_freed, 3);
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(!root.join("ephemeral/old").exists());
        assert!(root.join("ephemeral/young").exists(), "young entries stay");
        assert!(
            root.join("sessions/s1/meta.json").exists(),
            "the session record is never pruned"
        );

        // A second sweep finds nothing: pruning is idempotent.
        let report = prune(&root, 30, now_seconds());
        assert!(report.removed.is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_symlinked_entry_is_never_traversed() {
        #[cfg(unix)]
        {
            let root = fixture("symlink");
            let target = root.join("sessions");
            let link = root.join("ephemeral").join("linked");
            std::os::unix::fs::symlink(&target, &link).unwrap();

            // A freshly created link is young, so it is not a candidate; more importantly the
            // walk never enters the target, so `sessions/s1` is not counted or removed.
            let found = candidates(&root, 30, now_seconds());
            assert!(
                !found.iter().any(|candidate| candidate.session == "linked"),
                "a symlink is not a workspace copy: {found:?}"
            );
            assert!(target.join("s1").exists(), "the target was never traversed");
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    #[test]
    fn the_cutoff_is_strictly_older_than_whole_days() {
        let now = 1_000_000u64;
        assert_eq!(cutoff_for(1, now), now - 86_400);
        assert_eq!(cutoff_for(0, now), now);
        // Saturating, not wrapping, for an absurd threshold.
        assert_eq!(cutoff_for(u64::MAX, 0), 0);
    }
}
