//! Startup configuration, read from the environment once and then passed around.
//!
//! The one non-negotiable rule lives here: **no token, no process**. A console that came up
//! without `ORBIT_CONSOLE_TOKEN` would be an open control plane on whatever interface it
//! bound (or, at best, an unusable one), so an unset, blank or malformed token is a startup
//! failure with instructions rather than a warning or a generated default.
//!
//! Nothing here reads a provider credential. The console names no key, forwards no key and
//! has no code path that could (ADR 0006: the gateway is the only container holding one).

use std::net::SocketAddr;
use std::path::PathBuf;

use anyhow::{anyhow, Result};

/// The default listener: loopback only, on a port in the project's console range.
pub const DEFAULT_LISTEN: &str = "127.0.0.1:18991";

/// The default static UI directory, as `make ui` builds it.
pub const DEFAULT_UI_DIST: &str = "ui/dist";

/// The bearer token every request except `GET /api/health` must carry.
pub const TOKEN_VAR: &str = "ORBIT_CONSOLE_TOKEN";

/// Where to listen (`host:port`; the default is `127.0.0.1:18991`).
pub const LISTEN_VAR: &str = "ORBIT_CONSOLE_LISTEN";

/// The sessions root's parent, resolved exactly as the host and the TUI resolve it.
pub const HOME_VAR: &str = "ORBIT_HOME";

/// Optional override for the directory holding the built UI (`ui/dist` by default).
pub const UI_DIST_VAR: &str = "ORBIT_UI_DIST";

/// Everything the process needs to run. Built once at startup; the HTTP layer only reads it.
#[derive(Debug, Clone)]
pub struct Config {
    /// `$ORBIT_HOME`: sessions live at `<home>/sessions/<id>`.
    pub home: PathBuf,
    /// The bearer token. Never logged, never written to disk, never echoed in an error.
    pub token: String,
    /// The address to bind.
    pub listen: SocketAddr,
    /// Where the built static UI lives, if it exists.
    pub ui_dist: PathBuf,
}

impl Config {
    /// Read the configuration from the process environment.
    ///
    /// `$ORBIT_HOME` defaults to `./.orbit` through [`orbit_session::default_home`], so the
    /// console, the host and the TUI agree on where sessions are without a flag.
    pub fn from_env() -> Result<Self> {
        let home = orbit_session::default_home();
        Self::from_source(|name| std::env::var(name).ok(), Some(home))
    }

    /// The testable core of [`Config::from_env`].
    ///
    /// `get` returns a variable's raw value (if any), and `home` overrides the resolved
    /// `$ORBIT_HOME` — tests pass a fixture home instead of mutating process-global state.
    pub fn from_source(
        get: impl Fn(&str) -> Option<String>,
        home: Option<PathBuf>,
    ) -> Result<Self> {
        let home = home.unwrap_or_else(|| {
            get(HOME_VAR)
                .filter(|value| !value.trim().is_empty())
                .map(|value| PathBuf::from(value.trim()))
                // Keep the same default as `orbit_session::default_home`.
                .unwrap_or_else(|| PathBuf::from(".orbit"))
        });

        let token = read_token(&get)?;
        let listen = read_listen(&get)?;
        let ui_dist = get(UI_DIST_VAR)
            .filter(|value| !value.trim().is_empty())
            .map(|value| PathBuf::from(value.trim()))
            .unwrap_or_else(|| PathBuf::from(DEFAULT_UI_DIST));

        Ok(Self {
            home,
            token,
            listen,
            ui_dist,
        })
    }
}

/// The token, or a refusal with instructions. Fail closed: no fallback, no generated value.
fn read_token(get: &impl Fn(&str) -> Option<String>) -> Result<String> {
    // A token pasted from `$(openssl rand -hex 32)` often carries a trailing newline; strip
    // the ends, but refuse a token with interior whitespace rather than guessing which part
    // was meant (a bearer token cannot contain it anyway).
    let Some(raw) = get(TOKEN_VAR) else {
        return Err(anyhow!(missing_token_message()));
    };
    let token = raw.trim();
    if token.is_empty() {
        return Err(anyhow!(blank_token_message()));
    }
    if token.chars().any(char::is_whitespace) {
        return Err(anyhow!(whitespace_token_message()));
    }
    Ok(token.to_string())
}

/// The listen address, or a refusal. Empty means "the default", never "any interface".
fn read_listen(get: &impl Fn(&str) -> Option<String>) -> Result<SocketAddr> {
    let Some(raw) = get(LISTEN_VAR) else {
        return default_listen();
    };
    let raw = raw.trim();
    if raw.is_empty() {
        return default_listen();
    }
    match raw.parse::<SocketAddr>() {
        Ok(addr) => Ok(addr),
        Err(error) => Err(anyhow!(
            "{LISTEN_VAR} is not a socket address: {raw:?} ({error})\n\n\
             Write it as host:port, for example:\n\n    \
             export {LISTEN_VAR}=127.0.0.1:18991\n\n\
             The default, when the variable is unset, is {DEFAULT_LISTEN} — loopback only."
        )),
    }
}

fn default_listen() -> Result<SocketAddr> {
    DEFAULT_LISTEN
        .parse()
        .map_err(|error| anyhow!("internal: default listen address is invalid ({error})"))
}

fn missing_token_message() -> String {
    format!(
        "{TOKEN_VAR} is not set.\n\n\
         The console refuses to start without a bearer token: every request except\n\
         `GET /api/health` must carry `Authorization: Bearer <token>`, and a console with\n\
         no token would be an open control plane on whatever interface it binds.\n\n\
         Generate one and export it before starting, then keep it out of images, logs and\n\
         shell history:\n\n    \
         export {TOKEN_VAR}=\"$(openssl rand -hex 32)\"\n    \
         # or without openssl:\n    \
         export {TOKEN_VAR}=\"$(python3 -c 'import secrets; print(secrets.token_hex(32))')\"\n\n\
         The token is never printed or written to disk by this program."
    )
}

fn blank_token_message() -> String {
    format!(
        "{TOKEN_VAR} is set but empty.\n\n\
         An empty token would let any client in with `Authorization: Bearer `, so the\n\
         console treats it as missing and refuses to start. Set a real secret:\n\n    \
         export {TOKEN_VAR}=\"$(openssl rand -hex 32)\""
    )
}

fn whitespace_token_message() -> String {
    format!(
        "{TOKEN_VAR} contains whitespace.\n\n\
         A bearer token is a single opaque word as far as HTTP is concerned, so a token\n\
         with spaces or a newline inside cannot be sent back verbatim. Generate one:\n\n    \
         export {TOKEN_VAR}=\"$(openssl rand -hex 32)\""
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source<'a>(vars: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |name| {
            vars.iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| (*value).to_string())
        }
    }

    fn parse(vars: &[(&str, &str)]) -> Result<Config> {
        Config::from_source(source(vars), None)
    }

    #[test]
    fn an_unset_token_fails_closed_with_instructions() {
        let error = parse(&[]).unwrap_err().to_string();
        assert!(error.contains(TOKEN_VAR));
        assert!(
            error.contains("openssl rand"),
            "it must say how to generate one"
        );
        assert!(
            error.contains("/api/health"),
            "it must say what the token protects"
        );
    }

    #[test]
    fn a_blank_token_fails_closed() {
        for blank in ["", "   ", "\n\t"] {
            let error = parse(&[(TOKEN_VAR, blank)]).unwrap_err().to_string();
            assert!(
                error.contains(TOKEN_VAR),
                "blank token {blank:?} must be refused"
            );
        }
    }

    #[test]
    fn a_token_with_interior_whitespace_is_refused_but_edges_are_trimmed() {
        let error = parse(&[(TOKEN_VAR, "two words")]).unwrap_err().to_string();
        assert!(error.contains("whitespace"));

        // A newline dragged along by `$(cat token)` is trimmed, not rejected.
        let config = parse(&[(TOKEN_VAR, "  s3cret-token\n")]).unwrap();
        assert_eq!(config.token, "s3cret-token");
    }

    #[test]
    fn the_listener_defaults_to_loopback_and_is_overridable() {
        let config = parse(&[(TOKEN_VAR, "t")]).unwrap();
        assert_eq!(config.listen.to_string(), DEFAULT_LISTEN);
        assert!(config.listen.ip().is_loopback());

        let config = parse(&[(TOKEN_VAR, "t"), (LISTEN_VAR, "0.0.0.0:9000")]).unwrap();
        assert_eq!(config.listen.to_string(), "0.0.0.0:9000");

        // An empty value means the default, not "any interface".
        let config = parse(&[(TOKEN_VAR, "t"), (LISTEN_VAR, " ")]).unwrap();
        assert_eq!(config.listen.to_string(), DEFAULT_LISTEN);
    }

    #[test]
    fn an_invalid_listener_fails_with_the_variable_name_in_the_message() {
        let error = parse(&[(TOKEN_VAR, "t"), (LISTEN_VAR, "localhost:18991")])
            .unwrap_err()
            .to_string();
        assert!(error.contains(LISTEN_VAR));
        assert!(
            error.contains("127.0.0.1:18991"),
            "the message names a valid example"
        );
    }

    #[test]
    fn home_and_ui_dist_default_the_way_the_runtime_does() {
        let config = parse(&[(TOKEN_VAR, "t")]).unwrap();
        assert_eq!(config.home, PathBuf::from(".orbit"));
        assert_eq!(config.ui_dist, PathBuf::from("ui/dist"));

        let config = parse(&[
            (TOKEN_VAR, "t"),
            (HOME_VAR, "/state"),
            (UI_DIST_VAR, "/srv/ui"),
        ])
        .unwrap();
        assert_eq!(config.home, PathBuf::from("/state"));
        assert_eq!(config.ui_dist, PathBuf::from("/srv/ui"));
    }
}
