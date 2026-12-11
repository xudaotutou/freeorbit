//! `orbitd-audit`: verify, summarise, export and seal the gateway's usage ledger.
//!
//! Exit codes are part of the interface and are what a script (or a CI gate) branches on:
//!
//! - `0` — the check passed: the chain is intact (and the seal, when one was given);
//! - `1` — the ledger is broken: a hash mismatch, a broken link, a malformed line, or a seal
//!   that does not match the file;
//! - `2` — usage or I/O error: bad arguments, an unreadable file, a seal without its key. No
//!   verdict about the ledger was reached, which is deliberately distinct from "broken".
//!
//! Nothing here writes to the ledger. The only files this tool writes are seal files it is
//! explicitly asked to write.

use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, anyhow};
use orbit_audit::chain::{ChainBreak, ChainReport, read_ledger, read_raw_ledger, verify_chain};
use orbit_audit::export::{export, Filter, Format};
use orbit_audit::seal::{check_seal, compute_seal, read_key_file, read_seal, write_seal};
use orbit_audit::summary::{Spend, Summary, spend, summarize};
use serde::Serialize;

/// Exit code for a ledger that failed verification.
const EXIT_BROKEN: u8 = 1;
/// Exit code for a usage or I/O error.
const EXIT_USAGE: u8 = 2;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match dispatch(&args) {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            eprintln!("orbitd-audit: {error:#}");
            ExitCode::from(EXIT_USAGE)
        }
    }
}

fn dispatch(args: &[String]) -> Result<u8> {
    // `--help` anywhere is a request for help, not a mistyped option.
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        print_help();
        return Ok(0);
    }
    let Some(command) = args.first() else {
        print_help();
        return Err(anyhow!(
            "no command given (try `orbitd-audit --help`)"
        ));
    };
    let rest = &args[1..];
    match command.as_str() {
        "--help" | "-h" | "help" => {
            print_help();
            Ok(0)
        }
        "verify" => verify_command(rest),
        // `hashchain check` is the chain-only spelling, for a pipeline that has no seal: it is
        // literally the same walk, with the seal options refused by name.
        "hashchain" => {
            let Some(sub) = rest.first() else {
                return Err(anyhow!("hashchain needs a subcommand: check"));
            };
            if sub != "check" {
                return Err(anyhow!("unknown hashchain subcommand {sub:?}: expected check"));
            }
            let verify_args = &rest[1..];
            if verify_args.iter().any(|a| a == "--seal" || a == "--key-file") {
                return Err(anyhow!(
                    "`hashchain check` verifies the chain only; use `verify --seal <file> --key-file <key>` for a seal"
                ));
            }
            verify_command(verify_args)
        }
        "summary" => summary_command(rest),
        "spend" => spend_command(rest),
        "export" => export_command(rest),
        "seal" => seal_command(rest),
        other => Err(anyhow!(
            "unknown command {other:?} (try `orbitd-audit --help`)"
        )),
    }
}

fn print_help() {
    println!(
        "\
orbitd-audit — verify, summarise, export and seal the gateway's usage ledger

usage:
  orbitd-audit verify <usage.jsonl> [--json] [--seal <file.seal> --key-file <key>]
  orbitd-audit hashchain check <usage.jsonl> [--json]
  orbitd-audit summary <usage.jsonl> [--json] [--by-owner]
  orbitd-audit spend <usage.jsonl> --owner <name> [--json]
  orbitd-audit export <usage.jsonl> --format jsonl|csv [--since <unix-seconds>] [--until <unix-seconds>] [--model <name>]
  orbitd-audit seal <usage.jsonl> --key-file <key> [--out <file.seal>]

The ledger is the gateway's record of forwarded model calls: one JSON line per call, each
line carrying `prev` (the previous line's hash) and `hash` (SHA-256 of the line). `verify`
recomputes both and reports the first line that does not add up. A seal is an HMAC-SHA256
over the whole file under an operator-held key; it is what catches truncation and edits that
leave a still-valid chain.

When the gateway runs with ORBIT_LEDGER_OWNER, each line also carries an `owner` field, and
`summary` groups by it (lines without one are shown as `unowned`) while `spend --owner <name>`
totals one owner's calls. That label is attribution, not authentication: the gateway copies
it from its environment, so it is only as trustworthy as the process configuration.

exit codes:
  0  the check passed
  1  the ledger is broken (chain break, seal mismatch)
  2  usage or I/O error (nothing was checked)"
    );
}

// ---------------------------------------------------------------------------------------
// Argument parsing
// ---------------------------------------------------------------------------------------

/// Take the value of an option that needs one, advancing the cursor past it.
fn take_value(args: &[String], index: &mut usize, option: &str) -> Result<String> {
    let value = args
        .get(*index + 1)
        .ok_or_else(|| anyhow!("{option} needs a value"))?;
    *index += 2;
    Ok(value.clone())
}

/// Consume one non-option argument as the ledger path, refusing a second one.
fn take_path(slot: &mut Option<PathBuf>, value: &str, command: &str) -> Result<()> {
    if slot.is_some() {
        return Err(anyhow!(
            "{command} takes exactly one ledger path (already got {})",
            slot.as_ref().unwrap().display()
        ));
    }
    *slot = Some(PathBuf::from(value));
    Ok(())
}

fn parse_i64(value: &str, option: &str) -> Result<i64> {
    value
        .parse::<i64>()
        .with_context(|| format!("{option} expects unix seconds as an integer, got {value:?}"))
}

fn require_path(path: Option<PathBuf>, command: &str, hint: &str) -> Result<PathBuf> {
    path.ok_or_else(|| anyhow!("{command} needs a ledger path: {hint}"))
}

// ---------------------------------------------------------------------------------------
// verify / hashchain check
// ---------------------------------------------------------------------------------------

struct VerifyOptions {
    ledger: PathBuf,
    json: bool,
    seal: Option<PathBuf>,
    key_file: Option<PathBuf>,
}

fn parse_verify_args(args: &[String]) -> Result<VerifyOptions> {
    let mut ledger = None;
    let mut json = false;
    let mut seal = None;
    let mut key_file = None;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--json" => {
                json = true;
                index += 1;
            }
            "--seal" => {
                let value = take_value(args, &mut index, "--seal")?;
                seal = Some(PathBuf::from(value));
            }
            "--key-file" => {
                let value = take_value(args, &mut index, "--key-file")?;
                key_file = Some(PathBuf::from(value));
            }
            option if option.starts_with('-') => {
                return Err(anyhow!("unknown option {option:?} for verify"));
            }
            value => {
                take_path(&mut ledger, value, "verify")?;
                index += 1;
            }
        }
    }
    if seal.is_some() && key_file.is_none() {
        return Err(anyhow!(
            "--seal needs --key-file: a seal is an HMAC under a key, and checking it without the key would prove nothing"
        ));
    }
    if key_file.is_some() && seal.is_none() {
        return Err(anyhow!("--key-file only has meaning together with --seal <file.seal>"));
    }
    Ok(VerifyOptions {
        ledger: require_path(ledger, "verify", "orbitd-audit verify <usage.jsonl>")?,
        json,
        seal,
        key_file,
    })
}

#[derive(Debug, Serialize)]
struct SealOutput {
    ok: bool,
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    lines: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hmac_verified: Option<bool>,
}

#[derive(Debug, Serialize)]
struct VerifyOutput<'a> {
    ok: bool,
    ledger: String,
    lines: usize,
    chain: &'a ChainReport,
    seal: Option<SealOutput>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    notes: Vec<String>,
}

fn verify_command(args: &[String]) -> Result<u8> {
    let options = parse_verify_args(args)?;
    let raw = read_raw_ledger(&options.ledger)?;
    let report = verify_chain(&raw);

    let mut notes = Vec::new();
    if raw.trailing_blank_lines > 0 {
        notes.push(format!(
            "{} trailing blank line(s) at the end of the file: the chain ignores them, the seal covers them",
            raw.trailing_blank_lines
        ));
    }
    if !raw.ends_with_newline {
        notes.push(
            "the file does not end with a newline: the chain covers line contents, the seal covers the bytes"
                .to_string(),
        );
    }

    // The seal, when asked for. It is checked over the exact bytes that were just read, so a
    // file changing between the two reads cannot produce a mixed verdict.
    let mut seal_output: Option<SealOutput> = None;
    let mut seal_ok = true;
    if let Some(seal_path) = &options.seal {
        let key_path = options.key_file.as_ref().expect("parser requires a key with --seal");
        let sealed = read_seal(seal_path)?;
        let key = read_key_file(key_path)?;
        // Reading the seal and the key is I/O: a failure there means "nothing was checked"
        // (exit 2). Only a seal that is readable and does not match is a verdict (exit 1).
        match check_seal(
            &sealed,
            &raw.bytes,
            &key,
            raw.lines.len() as u64,
            if report.ok() { Some(&report.head) } else { None },
        ) {
            Ok(check) => {
                seal_output = Some(SealOutput {
                    ok: true,
                    error: None,
                    bytes: Some(check.bytes),
                    lines: Some(check.lines),
                    hmac_verified: Some(true),
                });
            }
            Err(error) => {
                seal_ok = false;
                seal_output = Some(SealOutput {
                    ok: false,
                    error: Some(format!("{error:#}")),
                    bytes: None,
                    lines: None,
                    hmac_verified: None,
                });
            }
        }
    }

    let ok = report.ok() && seal_ok;
    if options.json {
        let output = VerifyOutput {
            ok,
            ledger: options.ledger.display().to_string(),
            lines: raw.lines.len(),
            chain: &report,
            seal: seal_output,
            notes,
        };
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else {
        render_verify_human(&options.ledger, &report, seal_output.as_ref(), &notes);
    }
    Ok(if ok { 0 } else { EXIT_BROKEN })
}

fn render_verify_human(
    ledger: &Path,
    report: &ChainReport,
    seal: Option<&SealOutput>,
    notes: &[String],
) {
    println!("usage ledger: {}", ledger.display());
    println!("lines: {}", report.lines);
    match &report.broken {
        None => println!("chain: OK (head {})", report.head),
        Some(broken) => {
            println!("chain: BROKEN at line {}", broken.line());
            for line in break_details(broken) {
                println!("  {line}");
            }
        }
    }
    if let Some(seal) = seal {
        match (&seal.error, seal.bytes, seal.lines) {
            (None, Some(bytes), Some(lines)) => {
                println!("seal: OK (hmac-sha256, {lines} line(s), {bytes} bytes)")
            }
            (Some(error), _, _) => {
                println!("seal: MISMATCH");
                for line in error.lines() {
                    println!("  {line}");
                }
            }
            _ => println!("seal: unknown"),
        }
    }
    for note in notes {
        println!("note: {note}");
    }
}

/// The expected/actual detail under a break, one fact per line.
/// The 1-based line a break was found at.
fn break_line(broken: &ChainBreak) -> usize {
    match broken {
        ChainBreak::HashMismatch { line, .. }
        | ChainBreak::PrevMismatch { line, .. }
        | ChainBreak::Malformed { line, .. } => *line,
    }
}

fn break_details(broken: &ChainBreak) -> Vec<String> {
    match broken {
        ChainBreak::HashMismatch {
            expected_hash,
            actual_hash,
            ..
        } => vec![
            "hash mismatch: the line's bytes were changed".to_string(),
            format!("expected hash: {expected_hash}"),
            format!("actual hash:   {actual_hash}"),
        ],
        ChainBreak::PrevMismatch {
            expected_prev,
            actual_prev,
            ..
        } => vec![
            "chain link broken: a line before this one was changed, removed or reordered"
                .to_string(),
            format!("expected prev: {expected_prev}"),
            format!("actual prev:   {actual_prev}"),
        ],
        ChainBreak::Malformed { detail, .. } => {
            vec!["malformed ledger line".to_string(), detail.clone()]
        }
    }
}

// ---------------------------------------------------------------------------------------
// chain gate
// ---------------------------------------------------------------------------------------

/// What a reporting command's output says about the chain it read.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
enum ChainState {
    /// Every link adds up: the numbers below are the numbers the gateway wrote.
    Ok,
    /// Links are broken and the caller asked to read the file anyway (forensics).
    Broken,
}

/// Verify the chain before reporting any number, and refuse a broken one by default.
///
/// `summary`, `spend` and `export` used to parse the file without looking at its links, so a
/// single edited token count produced a confident total with exit 0 — the worst shape a
/// reporting tool can have, because the number looks exactly like a true one. A reader that
/// only ever sees "input 999999" has no way to know. So: check first, and make reading a
/// broken ledger an explicit, noisy choice (`--allow-broken`).
fn gate_chain(path: &Path, allow_broken: bool) -> Result<Option<ChainState>> {
    let raw = read_raw_ledger(path)?;
    let report = verify_chain(&raw);
    if report.ok() {
        return Ok(Some(ChainState::Ok));
    }
    let Some(broken) = report.broken.as_ref() else {
        return Ok(Some(ChainState::Ok));
    };
    let line = break_line(broken);
    let break_description = break_details(broken).join("; ");
    if !allow_broken {
        eprintln!(
            "{}: the ledger's hash chain is broken at line {} — {}\n\n\
             These numbers would not be evidence of anything. Run `orbitd-audit verify {}` for \
             the full report, or pass --allow-broken to read the file anyway (forensics only; \
             the totals will be wrong).",
            path.display(),
            line,
            break_description,
            path.display()
        );
        // Exit 1, the same code `verify` uses for a break: "the evidence is broken", not
        // "you used the tool wrong" (2) and not success.
        return Ok(None);
    }
    eprintln!(
        "orbitd-audit: WARNING: the chain is broken at line {} ({}); reading anyway because \
         --allow-broken was given. These totals are NOT evidence.",
        line,
        break_description
    );
    Ok(Some(ChainState::Broken))
}

// ---------------------------------------------------------------------------------------
// summary
// ---------------------------------------------------------------------------------------

#[derive(Debug, Serialize)]
struct SummaryOutput<'a> {
    ledger: String,
    /// `ok` when the chain verified before these numbers were computed.
    chain: ChainState,
    #[serde(flatten)]
    summary: &'a Summary,
}

fn summary_command(args: &[String]) -> Result<u8> {
    let mut ledger = None;
    let mut json = false;
    let mut allow_broken = false;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--json" => {
                json = true;
                index += 1;
            }
            // The owner grouping is in the default output (and `by_owner` in --json); the flag
            // exists so a script written against an explicit request keeps working, and as
            // documentation of the view.
            "--by-owner" => index += 1,
            "--allow-broken" => {
                allow_broken = true;
                index += 1;
            }
            option if option.starts_with('-') => {
                return Err(anyhow!("unknown option {option:?} for summary"));
            }
            value => {
                take_path(&mut ledger, value, "summary")?;
                index += 1;
            }
        }
    }
    let ledger = require_path(ledger, "summary", "orbitd-audit summary <usage.jsonl>")?;
    let Some(chain) = gate_chain(&ledger, allow_broken)? else {
        return Ok(1);
    };
    let parsed = read_ledger(&ledger)?;
    let summary = summarize(&parsed);
    if json {
        let output = SummaryOutput {
            ledger: ledger.display().to_string(),
            chain,
            summary: &summary,
        };
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else {
        print!("{}", summary.render(&ledger.display().to_string()));
    }
    Ok(0)
}

// ---------------------------------------------------------------------------------------
// spend
// ---------------------------------------------------------------------------------------

#[derive(Debug, Serialize)]
struct SpendOutput<'a> {
    ledger: String,
    /// `ok` when the chain verified before this total was computed.
    chain: ChainState,
    #[serde(flatten)]
    spend: &'a Spend,
}

fn spend_command(args: &[String]) -> Result<u8> {
    let mut ledger = None;
    let mut owner = None;
    let mut json = false;
    let mut allow_broken = false;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--json" => {
                json = true;
                index += 1;
            }
            "--owner" => {
                let value = take_value(args, &mut index, "--owner")?;
                owner = Some(value);
            }
            "--allow-broken" => {
                allow_broken = true;
                index += 1;
            }
            option if option.starts_with('-') => {
                return Err(anyhow!("unknown option {option:?} for spend"));
            }
            value => {
                take_path(&mut ledger, value, "spend")?;
                index += 1;
            }
        }
    }
    let ledger = require_path(ledger, "spend", "orbitd-audit spend <usage.jsonl> --owner <name>")?;
    let owner = owner.ok_or_else(|| {
        anyhow!(
            "spend needs --owner <name>: `orbitd-audit spend <usage.jsonl> --owner alice` (the reserved name `unowned` totals the lines with no owner)"
        )
    })?;
    let Some(chain) = gate_chain(&ledger, allow_broken)? else {
        return Ok(1);
    };
    let parsed = read_ledger(&ledger)?;
    // An owner with no calls is a zero total and exit 0, not an error: "nothing spent yet" is
    // a legitimate answer and a script has no reason to special-case it.
    let spend = spend(&parsed, &owner);
    if json {
        let output = SpendOutput {
            ledger: ledger.display().to_string(),
            chain,
            spend: &spend,
        };
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else {
        print!("{}", spend.render(&ledger.display().to_string()));
    }
    Ok(0)
}

// ---------------------------------------------------------------------------------------
// export
// ---------------------------------------------------------------------------------------

fn export_command(args: &[String]) -> Result<u8> {
    let mut ledger = None;
    let mut format = None;
    let mut filter = Filter::default();
    let mut allow_broken = false;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--format" => {
                let value = take_value(args, &mut index, "--format")?;
                format = Some(
                    value
                        .parse::<Format>()
                        .map_err(|error: String| anyhow!(error))?,
                );
            }
            "--since" => {
                let value = take_value(args, &mut index, "--since")?;
                filter.since = Some(parse_i64(&value, "--since")?);
            }
            "--until" => {
                let value = take_value(args, &mut index, "--until")?;
                filter.until = Some(parse_i64(&value, "--until")?);
            }
            "--model" => {
                let value = take_value(args, &mut index, "--model")?;
                filter.model = Some(value);
            }
            "--allow-broken" => {
                allow_broken = true;
                index += 1;
            }
            option if option.starts_with('-') => {
                return Err(anyhow!("unknown option {option:?} for export"));
            }
            value => {
                take_path(&mut ledger, value, "export")?;
                index += 1;
            }
        }
    }
    let ledger = require_path(ledger, "export", "orbitd-audit export <usage.jsonl> --format jsonl|csv")?;
    let format = format.ok_or_else(|| {
        anyhow!("export needs --format: `--format jsonl` for the exact lines, `--format csv` for a table")
    })?;
    // An export is the file a person hands to someone else as a record. Refusing to produce
    // one from a broken chain is the whole point.
    if gate_chain(&ledger, allow_broken)?.is_none() {
        return Ok(1);
    }
    let parsed = read_ledger(&ledger)?;
    let stdout = io::stdout();
    let mut out = BufWriter::new(stdout.lock());
    let rows = match export(&parsed, format, &filter, &mut out) {
        Ok(rows) => rows,
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => return Ok(0),
        Err(error) => return Err(error).context("could not write the export"),
    };
    // The data goes to stdout and only the data; the count goes to stderr so a pipeline can
    // consume stdout whole.
    let _ = out.flush();
    eprintln!(
        "orbitd-audit: exported {rows} line(s) from {} as {format}",
        ledger.display()
    );
    Ok(0)
}

// ---------------------------------------------------------------------------------------
// seal
// ---------------------------------------------------------------------------------------

fn seal_command(args: &[String]) -> Result<u8> {
    let mut ledger = None;
    let mut key_file = None;
    let mut out_path = None;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--key-file" => {
                let value = take_value(args, &mut index, "--key-file")?;
                key_file = Some(PathBuf::from(value));
            }
            "--out" => {
                let value = take_value(args, &mut index, "--out")?;
                out_path = Some(PathBuf::from(value));
            }
            option if option.starts_with('-') => {
                return Err(anyhow!("unknown option {option:?} for seal"));
            }
            value => {
                take_path(&mut ledger, value, "seal")?;
                index += 1;
            }
        }
    }
    let ledger = require_path(
        ledger,
        "seal",
        "orbitd-audit seal <usage.jsonl> --key-file <key> [--out <file.seal>]",
    )?;
    let key_file = key_file.ok_or_else(|| {
        anyhow!("seal needs --key-file <path>: the key is what makes the seal unforgeable")
    })?;
    let key = read_key_file(&key_file)?;

    // A seal over a chain that does not verify would bless the broken state; refuse instead.
    let raw = read_raw_ledger(&ledger)?;
    let report = verify_chain(&raw);
    if let Some(broken) = &report.broken {
        eprintln!(
            "orbitd-audit: refusing to seal {}: its chain does not verify (line {})",
            ledger.display(),
            broken.line()
        );
        return Ok(EXIT_BROKEN);
    }
    let last_hash = report.head.clone();
    let created_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs() as i64);
    let seal = compute_seal(
        &raw.bytes,
        raw.lines.len() as u64,
        &last_hash,
        &key,
        created_at,
    );
    let output_path = out_path.unwrap_or_else(|| PathBuf::from(format!("{}.seal", ledger.display())));
    write_seal(&output_path, &seal)?;
    println!(
        "sealed {}: {} line(s), {} bytes, hmac-sha256",
        ledger.display(),
        raw.lines.len(),
        raw.bytes.len()
    );
    println!("wrote {}", output_path.display());
    Ok(0)
}
