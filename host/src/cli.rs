//! The CLI: one command surface, one runtime.
//!
//! `orbitd run` is strictly one session. Several independent tasks are run by starting
//! several processes (or containers) — the host does not schedule a fleet, because
//! scheduling is either the agent's job (inside one task) or the operator's (outside).

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context, Result};

use crate::agent_host::Runtime;
use crate::sessions;
use crate::workspace;
use crate::skills;

pub fn component_path() -> PathBuf {
    std::env::var_os("ORBIT_AGENT_COMPONENT")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(format!(
                "{}/../dist/orbit-agent.component.wasm",
                env!("CARGO_MANIFEST_DIR")
            ))
        })
}

fn runtime(allow_subagents: bool) -> Result<Runtime> {
    Runtime::new(&component_path(), allow_subagents)
}

pub fn usage() -> &'static str {
    "usage: orbitd <command> [args]

  run [--session <id>] [--task-file <f>] [--allow-subagents] <task>
                                                   run one session (one task);
                                                   sub-agents are off unless allowed here
  sessions [--json]                                list sessions under $ORBIT_HOME
  show <id>                                        a session's record and result
  watch [<id>] [--json]                            follow a session's timeline here;
                                                    no service, no token, no browser
  say <id> <text>                                  append one line to a session's human channel
  stop <id>                                        ask a session to stop the running command
  ship <id> [file]                                 bundle a session for another node
  adopt <file>                                     unpack a session bundle here
  models                                           what the endpoint offers (context, price)
  prompt [--allow-subagents]                       the model-facing prompt
  version                                          driver and component versions
  doctor                                           what this process can do

  kernel prompt | kernel version | kernel step <turn> <ctx> <limit> <reply>
                                                   talk to the kernel test fixture

environment:
  ORBIT_AGENT_COMPONENT  the component to load
  ORBIT_HOME             root for sessions (default ./.orbit)
  ORBIT_WORKDIR          where commands run (default .)
  ORBIT_MODEL, ORBIT_API_BASE, ORBIT_API_KEY
  ORBIT_CTX_LIMIT, ORBIT_MAX_TURNS, ORBIT_PRICE_IN/OUT/CACHED, ORBIT_MAX_COST
  ORBIT_MOCK, ORBIT_MOCK_USAGE
  ORBIT_SKILLS           read-only skills to index for a run (default /skills)

sub-agents: off for every run unless --allow-subagents is given. ORBIT_SUBAGENTS is
deliberately ignored: an inherited environment must not start a second model loop.
"
}

pub async fn dispatch(args: Vec<String>) -> Result<()> {
    let mut args = args.into_iter();
    let Some(cmd) = args.next() else {
        print!("{}", usage());
        return Ok(());
    };
    let rest: Vec<String> = args.collect();
    match cmd.as_str() {
        "run" => run(&rest).await,
        "sessions" => list_sessions(&rest),
        "show" => show(&rest),
        "watch" => watch(&rest),
        "say" => say(&rest),
        "stop" => stop(&rest),
        "ship" => ship(&rest),
        "adopt" => adopt(&rest),
        "prompt" => {
            let allow = rest.iter().any(|a| a == "--allow-subagents");
            println!("{}", runtime(allow)?.prompt().await?);
            Ok(())
        }
        "version" => {
            println!("orbitd {}", env!("CARGO_PKG_VERSION"));
            let rt = runtime(false)?;
            println!("protocol {}", rt.version().await?);
            Ok(())
        }
        "doctor" => doctor().await,
        "models" => models(),
        "kernel" => crate::kernel_host::dispatch(&rest),
        "-h" | "--help" | "help" => {
            print!("{}", usage());
            Ok(())
        }
        other => Err(anyhow!("unknown command {other}\n\n{}", usage())),
    }
}

/// One task, one session. A second positional task is refused on purpose.
async fn run(args: &[String]) -> Result<()> {
    let mut session = None;
    let mut task_file = None;
    let mut allow_subagents = false;
    let mut ephemeral = false;
    let mut apply = false;
    let mut task_parts: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--session" => {
                let id = args
                    .get(i + 1)
                    .ok_or_else(|| anyhow!("--session needs an id"))?
                    .clone();
                // An empty value would name the sessions root itself, and a traversal would
                // leave it: both are refused here, before anything is created.
                sessions::validate_id(&id)?;
                session = Some(id);
                i += 2;
            }
            "--allow-subagents" => {
                allow_subagents = true;
                i += 1;
            }
            // The workspace is copied first and the copy is thrown away: the one part of
            // "irreversible actions" an approval prompt cannot fix (see docs/roadmap.md).
            "--ephemeral" => {
                ephemeral = true;
                i += 1;
            }
            // A person's flag, not the model's: copy the changes back into the real tree.
            "--apply" => {
                apply = true;
                i += 1;
            }
            "--task-file" => {
                task_file = Some(
                    args.get(i + 1)
                        .ok_or_else(|| anyhow!("--task-file needs a path"))?
                        .clone(),
                );
                i += 2;
            }
            flag if flag.starts_with("--") => return Err(anyhow!("unknown option {flag}")),
            _ => {
                task_parts.push(args[i].clone());
                i += 1;
            }
        }
    }

    if std::env::var_os("ORBIT_EPHEMERAL").is_some_and(|v| !v.is_empty()) {
        ephemeral = true;
    }
    if apply && !ephemeral {
        return Err(anyhow!(
            "--apply needs --ephemeral: there is nothing to apply from when the session ran in the real tree"
        ));
    }
    if task_file.is_none() && task_parts.len() > 1 {
        return Err(anyhow!(
            "one process runs one session, but {} tasks were given.\n\nStart one process per task, e.g. `orbitd run \"a\" & orbitd run \"b\" &`, quote a task that contains spaces, or pass --task-file.",
            task_parts.len()
        ));
    }
    let task = match task_file {
        Some(path) => fs::read_to_string(&path)
            .with_context(|| format!("reading the task file {path}"))?,
        None => task_parts.join(" "),
    };
    if task.trim().is_empty() {
        return Err(anyhow!(
            "run needs a task.\n\nOne process runs one session; for several tasks start several\nprocesses, e.g. `orbitd run \"a\" & orbitd run \"b\" &`."
        ));
    }

    let id = session.unwrap_or_else(sessions::new_session_id);
    // Skills are read once, before the loop starts. The index is data the model may read —
    // it is never put into the prompt — and no failure here may stop the session.
    match skills::generate_index(&sessions::session_dir(&id)) {
        Ok(0) => {}
        Ok(n) => {
            if std::env::var_os("ORBIT_QUIET").is_none_or(|v| v.is_empty()) {
                eprintln!("orbitd: {n} skill(s) indexed");
            }
        }
        Err(reason) => eprintln!("orbitd: skills: {reason} (continuing without a skill index)"),
    }
    // Copy the tree in before the runtime reads ORBIT_WORKDIR, then point the session at the
    // copy. Nothing else knows: the guest, the prompt and the commands all see a directory.
    let copy = if ephemeral {
        let source = std::env::var("ORBIT_WORKDIR").unwrap_or_else(|_| ".".to_string());
        let ws = match workspace::prepare(&id, Path::new(&source)) {
            Ok(ws) => {
                let (files, bytes) = ws.size();
                if std::env::var_os("ORBIT_QUIET").is_none_or(|v| v.is_empty()) {
                    eprintln!(
                        "orbitd: ephemeral workspace: {files} file(s), {bytes} bytes copied from {}",
                        ws.source.display()
                    );
                }
                std::env::set_var("ORBIT_WORKDIR", &ws.workdir);
                Some(ws)
            }
            // No copy means the run would edit the real tree: refuse rather than guess.
            Err(reason) => return Err(anyhow!("{reason}")),
        };
        ws
    } else {
        None
    };

    let summary = runtime(allow_subagents)?.run(task, id.clone()).await?;
    println!("{summary}");

    if let Some(ws) = copy {
        let diff = ws.diff()?;
        ws.write_diff(&diff)?;
        let (added, removed, modified) = diff.counts();
        eprintln!(
            "orbitd: workspace: {added} added, {removed} removed, {modified} modified (diff at {})",
            ws.diff_path.display()
        );
        if !diff.is_empty() {
            eprint!("{}", diff.summary());
        }
        if apply {
            ws.apply(&diff)?;
            eprintln!("orbitd: workspace: changes applied to {}", ws.source.display());
        } else if !diff.is_empty() {
            eprintln!(
                "orbitd: the original tree is untouched; review {} then re-run with --apply, or apply it yourself",
                ws.diff_path.display()
            );
        }
    }
    Ok(())
}

/// What this endpoint offers, and whether the configured model is among it.
fn models() -> Result<()> {
    let client = crate::llm::Client::from_env().map_err(|e| anyhow!("{e}"))?;
    let listed = crate::llm::list_models(&client.base, &client.key, client.style)
        .map_err(|e| anyhow!("listing models at {}: {e}", client.base))?;
    println!(
        "{}  ({} style, {} models)",
        client.base,
        client.style.as_str(),
        listed.len()
    );
    for m in &listed {
        let context = m
            .context
            .map(|c| format!("{c:>9}"))
            .unwrap_or_else(|| "        ?".to_string());
        let price = match (m.price_in, m.price_out) {
            (Some(i), Some(o)) => format!("${i:.2}/${o:.2} per 1M"),
            _ => "-".to_string(),
        };
        let marker = if m.id == client.model { "*" } else { " " };
        println!("{marker} {context}  {:<52} {price}", m.id);
    }
    if !listed.iter().any(|m| m.id == client.model) {
        println!(
            "\nwarning: ORBIT_MODEL={} is not listed by this endpoint",
            client.model
        );
    }
    Ok(())
}

fn list_sessions(args: &[String]) -> Result<()> {
    let sessions = sessions::list()?;
    if args.iter().any(|a| a == "--json") {
        let rows: Vec<serde_json::Value> = sessions
            .iter()
            .map(|s| {
                serde_json::json!({
                    "session": s.id,
                    "status": s.status,
                    "turns": s.turns,
                    "cost_usd": s.cost_usd,
                    "task": s.task,
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }
    if sessions.is_empty() {
        println!("no sessions under {}", sessions::sessions_root().display());
        return Ok(());
    }
    for s in sessions {
        let task: String = s.task.chars().take(60).collect();
        println!(
            "{}\t{}\t{} turns\t${:.4}\t{}",
            s.id, s.status, s.turns, s.cost_usd, task
        );
    }
    Ok(())
}

fn show(args: &[String]) -> Result<()> {
    let id = args.first().ok_or_else(|| anyhow!("show needs a session id"))?;
    let dir = sessions::session_dir_checked(id)?;
    let meta = sessions::read_meta(id)?;
    println!("{}", render_meta(&meta)?);
    let result = dir.join("log/result.json");
    if let Ok(text) = fs::read_to_string(&result) {
        println!("\nresult:\n{text}");
    }
    Ok(())
}

/// `orbitd watch [<id>|--json]` — follow a session's timeline in the terminal.
///
/// The terminal view of a session: it needs no service, no token and no browser, so it works
/// over SSH on a machine where only files and `orbitd` exist. It prints the existing timeline,
/// then polls for new rows and stops when the session has finished and there is nothing left
/// to print — so it also composes: `orbitd watch x | grep '^\$ '`.
fn watch(args: &[String]) -> Result<()> {
    let json = args.iter().any(|a| a == "--json");
    let id = args.iter().find(|a| !a.starts_with('-')).cloned();
    let id = match id {
        Some(id) => {
            sessions::validate_id(&id)?;
            id
        }
        // No id: the newest session, which is what "watch" usually means at a prompt.
        None => sessions::list()?
            .into_iter()
            .next()
            .map(|s| s.id)
            .ok_or_else(|| anyhow!("no sessions under {}", sessions::sessions_root().display()))?,
    };
    let session = orbit_session::Session::open(&sessions::session_dir(&id))?;
    let mut seen = 0usize;
    // Printable rows first, so a person who attaches late still sees the story.
    let mut quiet_since_finish = 0usize;
    loop {
        let events = session.timeline(Some(seen.saturating_sub(1)));
        for event in &events {
            seen = event.seq + 1;
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "seq": event.seq,
                        "kind": format!("{:?}", event.kind).to_lowercase(),
                        "detail": event.detail,
                        "at": event.at,
                    })
                );
            } else {
                println!("{}", event.detail);
            }
        }
        let _ = std::io::stdout().flush();
        // Done means: the session is not running and two consecutive polls brought nothing.
        // One quiet poll is not enough — the host writes meta before its last event, or the
        // other way round, and exiting early would truncate the tail.
        if !session.is_running() {
            quiet_since_finish += 1;
            if quiet_since_finish >= 2 {
                return Ok(());
            }
        } else {
            quiet_since_finish = 0;
        }
        std::thread::sleep(std::time::Duration::from_millis(300));
    }
}

/// `orbitd say <id> <text>` — append one line to a session's human channel.
///
/// The path comes from the same function the console API uses (`orbit_session::human_inbox_for`),
/// so a line written here lands where the running host reads it — including for a session the
/// console started, whose channel is `<home>/human/<id>/`.
fn say(args: &[String]) -> Result<()> {
    let (id, text) = split_id_and_text(args, "say")?;
    sessions::validate_id(&id)?;
    let home = sessions::home();
    orbit_session::send_human(&home, &id, &text)
        .with_context(|| format!("could not write the human channel of {id}"))?;
    println!("sent to {id} ({})", orbit_session::human_inbox_for(&home, &id).display());
    Ok(())
}

/// `orbitd stop <id>` — ask the running host to stop the command in flight.
fn stop(args: &[String]) -> Result<()> {
    let id = args
        .first()
        .ok_or_else(|| anyhow!("stop needs a session id"))?;
    sessions::validate_id(id)?;
    let path = sessions::session_dir_checked(id)?.join("stop");
    std::fs::write(&path, b"").with_context(|| format!("could not touch {}", path.display()))?;
    println!("asked {id} to stop its current command ({})", path.display());
    Ok(())
}

/// Split `<id> <text...>`: the id is one argument, the rest is the message (spaces kept).
fn split_id_and_text(args: &[String], command: &str) -> Result<(String, String)> {
    let id = args
        .first()
        .ok_or_else(|| anyhow!("{command} needs a session id and a message"))?
        .clone();
    let text = args[1..].join(" ");
    if text.trim().is_empty() {
        return Err(anyhow!(
            "{command} needs a message after the id: `orbitd {command} <id> \"...\"`"
        ));
    }
    Ok((id, text))
}

/// `meta.json` keeps times as `epoch:<seconds>` so the format has no timezone assumptions.
/// A person reading `show` should not have to decode that, so it is rendered here and the
/// stored value is left alone.
fn render_meta(meta: &serde_json::Value) -> Result<String> {
    let mut shown = meta.clone();
    for key in ["started", "finished"] {
        let Some(text) = shown.get(key).and_then(|v| v.as_str()) else {
            continue;
        };
        if let Some(seconds) = text.strip_prefix("epoch:").and_then(|s| s.parse::<u64>().ok()) {
            shown[key] = serde_json::json!(human_time(seconds));
        }
    }
    Ok(serde_json::to_string_pretty(&shown)?)
}

/// Seconds since the epoch as a UTC timestamp, without pulling in a date library.
fn human_time(seconds: u64) -> String {
    let (days, rem) = (seconds / 86_400, seconds % 86_400);
    let (h, m, s) = (rem / 3_600, (rem % 3_600) / 60, rem % 60);
    // civil-from-days (Howard Hinnant's algorithm), shifted to the Unix epoch
    let z = days as i64 + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };
    format!("{year:04}-{month:02}-{d:02}T{h:02}:{m:02}:{s:02}Z")
}

fn ship(args: &[String]) -> Result<()> {
    let id = args.first().ok_or_else(|| anyhow!("ship needs a session id"))?;
    let dir = sessions::session_dir_checked(id)?;
    if !dir.is_dir() {
        return Err(anyhow!("no session {id} at {}", dir.display()));
    }
    let out = match args.get(1) {
        Some(path) => PathBuf::from(path),
        None => PathBuf::from(format!("{id}.orbitpack")),
    };

    // A bundle is the session directory plus a manifest of what it contains, so the other
    // node can refuse a truncated or mismatched transfer.
    let mut files = Vec::new();
    collect(&dir, &dir, &mut files)?;
    let mut manifest = String::from("{\"session\":");
    manifest.push_str(&serde_json::to_string(id)?);
    manifest.push_str(",\"files\":{");
    for (i, (rel, _)) in files.iter().enumerate() {
        if i > 0 {
            manifest.push(',');
        }
        manifest.push_str(&serde_json::to_string(rel)?);
        manifest.push(':');
        manifest.push_str(&serde_json::to_string(&sha256_file(&dir.join(rel))?)?);
    }
    manifest.push_str("}}");

    let file = fs::File::create(&out)?;
    let enc = flate2::write::GzEncoder::new(file, flate2::Compression::default());
    let mut tar = tar::Builder::new(enc);
    let mut header = tar::Header::new_gnu();
    header.set_size(manifest.len() as u64);
    header.set_mode(0o644);
    header.set_cksum();
    tar.append_data(&mut header, "manifest.json", manifest.as_bytes())?;
    for (rel, abs) in &files {
        tar.append_path_with_name(abs, rel)?;
    }
    tar.into_inner()?.finish()?;
    println!(
        "shipped {id} -> {} ({} files, {} bytes)",
        out.display(),
        files.len(),
        fs::metadata(&out).map(|m| m.len()).unwrap_or(0)
    );
    Ok(())
}

fn adopt(args: &[String]) -> Result<()> {
    let bundle = args
        .first()
        .ok_or_else(|| anyhow!("adopt needs a bundle path"))?;
    let file = fs::File::open(bundle).with_context(|| format!("opening {bundle}"))?;
    let mut ar = tar::Archive::new(flate2::read::GzDecoder::new(file));
    let staging = sessions::sessions_root().join(format!(".adopt-{}", std::process::id()));
    let _ = fs::remove_dir_all(&staging);
    fs::create_dir_all(&staging)?;
    ar.unpack(&staging)?;

    let manifest_path = staging.join("manifest.json");
    let manifest: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(&manifest_path).with_context(|| "the bundle has no manifest.json")?,
    )?;
    let id = manifest["session"]
        .as_str()
        .ok_or_else(|| anyhow!("the manifest has no session id"))?
        .to_string();

    // Verify every file against the manifest before it can land.
    if let Some(files) = manifest["files"].as_object() {
        for (rel, expected) in files {
            let actual = sha256_file(&staging.join(rel))?;
            if Some(actual.as_str()) != expected.as_str() {
                let _ = fs::remove_dir_all(&staging);
                return Err(anyhow!("bundle corrupted: {rel} does not match its hash"));
            }
        }
    }
    fs::remove_file(&manifest_path).ok();

    // The id came out of the bundle's own manifest, i.e. from another machine. Validate it
    // and then prove the join stayed inside the sessions root, because the next lines delete
    // whatever is there before moving the bundle in.
    sessions::validate_id(&id)?;
    let dest = sessions::session_dir(&id);
    let root = sessions::sessions_root();
    let canonical_root = root.canonicalize().unwrap_or_else(|_| root.clone());
    let parent = dest.parent().unwrap_or(&root).to_path_buf();
    let canonical_parent = parent.canonicalize().unwrap_or_else(|_| parent.clone());
    if !canonical_parent.starts_with(&canonical_root) {
        let _ = fs::remove_dir_all(&staging);
        return Err(anyhow!(
            "the bundle names a session outside {}: {id:?}",
            root.display()
        ));
    }
    if dest.exists() {
        fs::remove_dir_all(&dest)?;
    }
    fs::create_dir_all(dest.parent().unwrap())?;
    fs::rename(&staging, &dest)?;
    println!("adopted {id}");
    Ok(())
}

fn collect(root: &Path, dir: &Path, out: &mut Vec<(String, PathBuf)>) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.file_name().map(|n| n == ".lock").unwrap_or(false) {
            continue;
        }
        if path.is_dir() {
            collect(root, &path, out)?;
        } else {
            let rel = path
                .strip_prefix(root)?
                .to_string_lossy()
                .to_string();
            out.push((rel, path));
        }
    }
    Ok(())
}

fn sha256_file(path: &Path) -> Result<String> {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    let mut f = fs::File::open(path)?;
    std::io::copy(&mut f, &mut hasher)?;
    Ok(format!("{:x}", hasher.finalize()))
}

async fn doctor() -> Result<()> {
    let component = component_path();
    println!("component: {}", component.display());
    if let Ok(bytes) = fs::read(&component) {
        println!("  sha256:  {}", crate::agent_host::component_sha256(&component)?);
        println!("  bytes:   {}", bytes.len());
        match std::env::var("ORBIT_AGENT_SHA256") {
            Ok(pinned) if !pinned.trim().is_empty() => {
                let actual = crate::agent_host::component_sha256(&component)?;
                let matches = actual.eq_ignore_ascii_case(pinned.trim());
                println!(
                    "  pinned:  {} ({})",
                    pinned.trim(),
                    if matches { "matches" } else { "MISMATCH: a run will refuse to start" }
                );
            }
            _ => println!("  pinned:  (none; set ORBIT_AGENT_SHA256 to enforce)"),
        }
    } else {
        println!("  (missing)");
    }
    println!("sessions:  {}", sessions::sessions_root().display());
    println!("processes: {} reaping ({})", crate::reaper::mode(), crate::reaper::child_count());
    println!("commands:  {}", crate::agent_host::command_isolation());
    println!("sub-agents: off (default; enable a run with --allow-subagents)");
    if crate::agent_host::stale_subagents_env() {
        println!(
            "  warning:  ORBIT_SUBAGENTS is set but ignored; use the --allow-subagents flag"
        );
    }
    println!("workdir:   {}", std::env::var("ORBIT_WORKDIR").unwrap_or_else(|_| ".".into()));
    let rt = runtime(false)?;
    let harnesses = rt.harness_names();
    println!(
        "harnesses: {} (default: {})",
        harnesses.join(", "),
        crate::agent_host::DEFAULT_HARNESS
    );
    println!("protocol:  {}", rt.version().await?);
    if let Ok(client) = crate::llm::Client::from_env() {
        println!(
            "model:     {} via {} ({})",
            client.model,
            client.style.as_str(),
            client.base
        );
        if client.keyless {
            println!("credential: no key here (credential gateway)");
        } else {
            // Be specific about what this mode means: the model's own commands run as the
            // same uid, so they can read this process's environment — inherited, and via
            // /proc/<pid>/environ. Clearing the child's environment would not help.
            println!("credential: key in this process");
            println!(
                "           warning: the model's commands run as the same uid and can read \
                 this environment (inherited, and /proc/<pid>/environ)."
            );
            println!(
                "           for anything but development, use the credential gateway \
                 (deploy/compose.yaml or container/run.sh)."
            );
        }
        println!("context:   {} tokens", crate::llm::resolve_context_limit());
    } else {
        println!("model:     (no ORBIT_API_KEY and no gateway; mock runs only)");
    }
    let _ = std::io::stdout().flush();
    Ok(())
}
