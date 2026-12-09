//! Ownership of the process tree a session creates.
//!
//! A command runs in its own process group, and the deadline kills the group. That covers
//! everything a shell command normally spawns — but not a command that calls `setsid`: it
//! leaves the group, and once its parent dies it is reparented to the nearest *subreaper*,
//! or to PID 1.
//!
//! So the host declares itself a subreaper and sweeps: any child of ours that no command
//! owns is a stray, and strays are killed and reaped. In the container we are already PID 1
//! (the process is the init), so orphans arrive here anyway; the flag is what makes the same
//! guarantee hold when the host runs under a supervisor instead.
//!
//! Reaping deliberately uses `waitpid(<pid>)` on the specific stray, never `waitpid(-1)`:
//! tokio owns its own children and reaps them with pid-specific waits, and stealing those
//! would make `Child::wait` fail with ECHILD.

use std::collections::HashSet;

/// `PR_SET_CHILD_SUBREAPER` / `PR_GET_CHILD_SUBREAPER`: stable prctl numbers, but not
/// exported for linux-gnu by the libc crate.
const PR_SET_CHILD_SUBREAPER: libc::c_int = 36;
const PR_GET_CHILD_SUBREAPER: libc::c_int = 37;

/// Ask the kernel to reparent orphaned descendants to us instead of PID 1.
///
/// Returns whether the flag is now set. Failure is not fatal: in the container we are PID 1
/// already, so orphans arrive here regardless.
pub fn become_subreaper() -> bool {
    let rc = unsafe { libc::prctl(PR_SET_CHILD_SUBREAPER, 1 as libc::c_ulong, 0, 0, 0) };
    rc == 0 && is_subreaper()
}

pub fn is_subreaper() -> bool {
    let mut value: libc::c_int = 0;
    let rc = unsafe {
        libc::prctl(
            PR_GET_CHILD_SUBREAPER,
            &mut value as *mut libc::c_int as libc::c_ulong,
            0,
            0,
            0,
        )
    };
    rc == 0 && value == 1
}

fn is_init() -> bool {
    std::process::id() == 1
}

/// How ownership works for this process, for `doctor` to print.
pub fn mode() -> &'static str {
    if is_init() {
        "pid 1 (container init)"
    } else if is_subreaper() {
        "subreaper"
    } else {
        "none"
    }
}

struct Child {
    pid: i32,
    state: char,
}

/// Direct children of this process, read from /proc.
fn children() -> Vec<Child> {
    let mut out = Vec::new();
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return out;
    };
    let me = std::process::id() as i32;
    for entry in dir.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|s| s.parse::<i32>().ok()) else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        // `pid (comm) state ppid ...` — comm may contain spaces and parentheses, so parse
        // from the last ')'.
        let Some(rest) = stat.rfind(')').map(|i| &stat[i + 1..]) else {
            continue;
        };
        let mut fields = rest.split_whitespace();
        let Some(state) = fields.next().and_then(|s| s.chars().next()) else {
            continue;
        };
        let Some(ppid) = fields.next().and_then(|s| s.parse::<i32>().ok()) else {
            continue;
        };
        if ppid == me {
            out.push(Child { pid, state });
        }
    }
    out
}

/// What a sweep did.
#[derive(Debug, Default, PartialEq)]
pub struct Swept {
    pub killed: usize,
    pub reaped: usize,
}

/// Kill and reap children that belong to no running command.
///
/// `known` is the set of pids/process groups the host is deliberately running. Everything
/// else that reports this process as its parent is a stray: a `setsid` escapee that has been
/// reparented to us, or a zombie left by one. Rounds repeat because killing a stray hands
/// its own children to us, so the tree collapses one level at a time.
pub async fn sweep(known: &HashSet<i32>) -> Swept {
    let mut swept = Swept::default();
    for _ in 0..5 {
        let strays: Vec<Child> = children()
            .into_iter()
            .filter(|child| !known.contains(&child.pid))
            .collect();
        if strays.is_empty() {
            break;
        }
        for child in strays {
            if child.state == 'Z' || child.state == 'X' {
                // Only this pid: tokio reaps its own children, and stealing them would
                // break `Child::wait`.
                let rc = unsafe { libc::waitpid(child.pid, std::ptr::null_mut(), libc::WNOHANG) };
                if rc == child.pid {
                    swept.reaped += 1;
                }
            } else {
                unsafe {
                    libc::kill(child.pid, libc::SIGKILL);
                }
                swept.killed += 1;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    swept
}

/// Children still unknown to the host, for tests and `doctor`.
pub fn stray_count(known: &HashSet<i32>) -> usize {
    children()
        .into_iter()
        .filter(|child| !known.contains(&child.pid))
        .count()
}

/// One line per direct child, for debugging: `pid state ppid`.
pub fn describe_children() -> Vec<String> {
    children()
        .into_iter()
        .map(|c| format!("{} state={} ", c.pid, c.state))
        .collect()
}

/// Number of direct children, known or not.
pub fn child_count() -> usize {
    children().len()
}
