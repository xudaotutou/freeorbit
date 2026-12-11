//! The console binary: fail closed, bind, print, serve.
//!
//! Startup is intentionally loud and short:
//!
//! 1. read the configuration ([`Config::from_env`] — no token means no process);
//! 2. bind the listener *before* printing anything, so "listening on" is never a lie;
//! 3. print the address, the sessions root, whether a UI build was found, the launcher
//!    (if any) and the auth rule;
//! 4. serve, with SIGTERM/Ctrl-C draining in-flight requests.
//!
//! It never prints the token, never writes it anywhere, and never uses a provider key for a
//! model call. A configured launcher reads the provider key file only to hand the value to a
//! session's gateway container (see [`orbit_console::launcher`]).

use std::process::ExitCode;
use std::sync::Arc;

use anyhow::{anyhow, Result};
use orbit_console::config::{AuthMode, LauncherBackend, LISTEN_VAR};
use orbit_console::{serve_with_shutdown, AppState, Config};
use tokio::net::TcpListener;

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            // `{:#}` prints the whole anyhow chain, so a one-line bind failure plus the
            // hint beneath it survive. Configuration errors are single messages with the
            // instructions in them.
            eprintln!("orbitd-console: {error:#}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<()> {
    let config = Config::from_env()?;
    let requested = config.listen;
    // Build the launcher before binding: a misconfigured backend (for example
    // `ORBIT_LAUNCHER=k8s` with no kubectl) must fail startup, not the first request.
    let state = Arc::new(AppState::new(config)?);

    let listener = TcpListener::bind(requested).await.map_err(|error| {
        anyhow!(
            "could not listen on {requested}: {error}\n\n\
             Change the address with {LISTEN_VAR}, for example:\n\n    \
             export {LISTEN_VAR}=127.0.0.1:18991\n\n\
             The console has no TLS and one shared token, so loopback (or a proxy in front)\n\
             is the deployment it is built for."
        )
    })?;
    // With port 0 the kernel picked one; report the address clients actually need.
    let address = listener.local_addr().unwrap_or(requested);

    println!("orbitd-console listening on http://{address}");
    println!(
        "  sessions: {}",
        state.config.home.join("sessions").display()
    );
    if state.config.ui_dist.is_dir() {
        println!(
            "  ui:       {} (served at /)",
            state.config.ui_dist.display()
        );
    } else {
        println!(
            "  ui:       {} (not built; / says how)",
            state.config.ui_dist.display()
        );
    }
    match state.config.auth.mode {
        AuthMode::Token => println!(
            "  auth:     bearer token required for everything except /api/health (user {:?}, \
             administrator)",
            state.config.auth.token_user
        ),
        AuthMode::Header => println!(
            "  auth:     user from the {:?} header on the loopback listener{}",
            state.config.auth.user_header,
            if state.config.auth.proxy_secret.is_some() {
                format!(
                    " (proxy secret required in {:?})",
                    state.config.auth.proxy_secret_header
                )
            } else {
                String::new()
            }
        ),
        AuthMode::Jwt => println!(
            "  auth:     HS256 JWT required for everything except /api/health (issuer {}, \
             audience {}, admin role {:?})",
            state
                .config
                .auth
                .jwt_issuer
                .as_deref()
                .unwrap_or("unchecked"),
            state
                .config
                .auth
                .jwt_audience
                .as_deref()
                .unwrap_or("unchecked"),
            state.config.auth.admin_role
        ),
    }
    if state.config.max_sessions_per_owner > 0 {
        println!(
            "  quota:    {} active session(s) per owner",
            state.config.max_sessions_per_owner
        );
    }
    if state.config.max_spend_usd_per_owner > 0.0 {
        println!(
            "  spend:    ${:.2} per owner, from {}",
            state.config.max_spend_usd_per_owner,
            state.config.audit_file.display()
        );
    }
    match state.config.launcher.backend {
        LauncherBackend::None => {
            println!("  launcher: none (read-only; POST /api/sessions answers 501)")
        }
        LauncherBackend::Local => println!(
            "  launcher: local ({}; image {})",
            state.config.launcher.command, state.config.launcher.image
        ),
        LauncherBackend::K8s => println!(
            "  launcher: k8s ({}; image {}; namespace {}; key from {})",
            state.config.launcher.command,
            state.config.launcher.image,
            state
                .config
                .launcher
                .namespace
                .as_deref()
                .unwrap_or("the current context"),
            if state.config.launcher.key_secret.is_some() {
                "a Secret reference"
            } else {
                "the key file, inlined into the Pod spec"
            }
        ),
    }
    if state.config.retention_days > 0 {
        println!(
            "  retention: {} day(s); pruning ephemeral/ workspace copies now and every 6 hours",
            state.config.retention_days
        );
    }
    if !address.ip().is_loopback() {
        eprintln!(
            "orbitd-console: warning: listening on a non-loopback address in {} mode; the \
             console has no TLS, so put it behind a TLS-terminating proxy or a private network \
             (header mode is refused here on purpose: trusting a header off loopback delegates \
             authentication to the network)",
            state.config.auth.mode.as_str()
        );
    }

    // Retention runs in the background: once now (before the first request is likely), then
    // every six hours. It only touches `$ORBIT_HOME/ephemeral/`, never `sessions/`.
    if state.config.retention_days > 0 {
        tokio::spawn(orbit_console::retention::run_periodically(
            state.config.home.clone(),
            state.config.retention_days,
        ));
    }

    serve_with_shutdown(listener, state, shutdown_signal()).await?;
    println!("orbitd-console: stopped");
    Ok(())
}

/// Resolve on Ctrl-C or SIGTERM (the signal a container runtime sends).
///
/// If the SIGTERM stream cannot be installed, fall back to Ctrl-C rather than shutting down
/// immediately — a broken signal handler must not take the control plane with it.
async fn shutdown_signal() {
    #[cfg(unix)]
    if let Ok(mut terminate) =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
    {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = terminate.recv() => {}
        }
        return;
    }
    let _ = tokio::signal::ctrl_c().await;
}
