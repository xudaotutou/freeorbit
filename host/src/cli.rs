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
    let mut task_parts: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--session" => {
                session = Some(
                    args.get(i + 1)
                        .ok_or_else(|| anyhow!("--session needs an id"))?
                        .clone(),
                );
                i += 2;
            }
            "--allow-subagents" => {
                allow_subagents = true;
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
    let summary = runtime(allow_subagents)?.run(task, id.clone()).await?;
    println!("{summary}");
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
    let meta = sessions::read_meta(id)?;
    println!("{}", serde_json::to_string_pretty(&meta)?);
    let result = sessions::session_dir(id).join("log/result.json");
    if let Ok(text) = fs::read_to_string(&result) {
        println!("\nresult:\n{text}");
    }
    Ok(())
}

fn ship(args: &[String]) -> Result<()> {
    let id = args.first().ok_or_else(|| anyhow!("ship needs a session id"))?;
    let dir = sessions::session_dir(id);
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

    let dest = sessions::session_dir(&id);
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
    println!("sub-agents: off (default; enable a run with --allow-subagents)");
    if crate::agent_host::stale_subagents_env() {
        println!(
            "  warning:  ORBIT_SUBAGENTS is set but ignored; use the --allow-subagents flag"
        );
    }
    println!("workdir:   {}", std::env::var("ORBIT_WORKDIR").unwrap_or_else(|_| ".".into()));
    let rt = runtime(false)?;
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
