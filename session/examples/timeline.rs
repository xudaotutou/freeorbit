//! Print a session's timeline as plain text — the same events the console API serves and
//! `orbitd watch` prints, with no terminal involved.
//!
//! ```text
//! cargo run --example timeline -- /path/to/.orbit/sessions/<id>
//! cargo run --example timeline -- /path/to/.orbit/sessions/<id> 42   # only after seq 42
//! ```

use orbit_session::Session;

fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let Some(dir) = args.next() else {
        anyhow::bail!("usage: timeline <session dir> [since-seq]");
    };
    let since: Option<usize> = match args.next() {
        Some(raw) => Some(
            raw.parse()
                .map_err(|_| anyhow::anyhow!("since must be a number, got {raw:?}"))?,
        ),
        None => None,
    };
    let session = Session::open(std::path::Path::new(&dir))?;
    let meta = session.meta();
    println!(
        "{} · {} · {} turns · ${:.4} · {}",
        session.id(),
        meta.status,
        meta.turns,
        meta.cost_usd,
        meta.task
    );
    for event in session.timeline(since) {
        println!("{:>4} {:<7} {}", event.seq, event.kind, event.detail);
    }
    Ok(())
}
