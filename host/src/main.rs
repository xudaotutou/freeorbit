//! limes — the Limes host binary.
//!
//! The binary only parses arguments and dispatches; everything else lives in the library so
//! tests can drive the same code paths.

use std::process::ExitCode;

#[tokio::main]
async fn main() -> ExitCode {
    // Declare ownership of the whole process tree before anything is spawned.
    limes::reaper::become_subreaper();
    let args: Vec<String> = std::env::args().skip(1).collect();
    match limes::cli::dispatch(args).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("limes: {e:#}");
            // 130 is the conventional "stopped by SIGINT" exit code.
            if e.to_string().starts_with("interrupted") {
                ExitCode::from(130)
            } else {
                ExitCode::FAILURE
            }
        }
    }
}
