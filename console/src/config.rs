//! Startup configuration, read from the environment once and then passed around.
//!
//! The one non-negotiable rule lives here: **no token, no process**. A console that came up
//! without `ORBIT_CONSOLE_TOKEN` would be an open control plane on whatever interface it
//! bound (or, at best, an unusable one), so an unset, blank or malformed token is a startup
//! failure with instructions rather than a warning or a generated default.
//!
//! Nothing here reads a provider credential. This module parses only the *path* of the file a
//! configured launcher hands to a session's gateway container ([`PROVIDER_KEY_FILE_VAR`]); the
//! contents are read at launch time by `launcher::LocalLauncher`, are never logged or written,
//! and never reach the agent container (ADR 0006: the gateway is the only holder).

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

/// Which launch backend to use: `none` (read-only, the default) or `local`.
///
/// `none` keeps a read-only deployment working: the console still reads, shows and messages
/// sessions, but `POST /api/sessions` answers 501 instead of starting anything. Starting a
/// session is a deliberate operational choice, so it is opt-in.
pub const LAUNCHER_VAR: &str = "ORBIT_LAUNCHER";

/// The container runtime command the local launcher shells out to (`podman` by default).
pub const LAUNCHER_CMD_VAR: &str = "ORBIT_LAUNCHER_CMD";

/// The image a locally launched session runs (`freeorbit:dev` by default).
pub const LAUNCHER_IMAGE_VAR: &str = "ORBIT_LAUNCHER_IMAGE";

/// A file holding the provider key that the *gateway* sidecar of a launched session gets.
///
/// Only the gateway container receives this value; the agent container never does. The
/// console reads the file at launch time and hands it to the runtime's own environment (it
/// is never put on a command line, logged or written anywhere). Required when
/// `ORBIT_LAUNCHER=local`.
pub const PROVIDER_KEY_FILE_VAR: &str = "ORBIT_PROVIDER_KEY_FILE";

/// The default container runtime command.
pub const DEFAULT_LAUNCHER_CMD: &str = "podman";

/// The default image for a locally launched session.
pub const DEFAULT_LAUNCHER_IMAGE: &str = "freeorbit:dev";

/// Which launcher the console was configured with.
///
/// This is deliberately a tiny enum in `config`: the API uses it to answer 501 for `none`
/// without having to ask the launcher object, and the HTTP layer and the launcher can never
/// disagree about which backend was requested.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LauncherBackend {
    /// No session can be started here; the console is read-mostly (the default).
    None,
    /// One container pair per session, started through `ORBIT_LAUNCHER_CMD`.
    Local,
}

impl LauncherBackend {
    /// The name the API and the startup banner use.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Local => "local",
        }
    }
}

/// The launcher part of the configuration: which backend, and the knobs that backend needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LauncherSettings {
    pub backend: LauncherBackend,
    /// The runtime command (`podman`, `docker`, or a path to a wrapper script).
    pub command: String,
    /// The image a session container runs.
    pub image: String,
    /// The file the gateway's provider key is read from. Never its contents, only the path.
    pub provider_key_file: Option<PathBuf>,
}

impl Default for LauncherSettings {
    fn default() -> Self {
        Self {
            backend: LauncherBackend::None,
            command: DEFAULT_LAUNCHER_CMD.to_string(),
            image: DEFAULT_LAUNCHER_IMAGE.to_string(),
            provider_key_file: None,
        }
    }
}

/// Everything the process needs to run. Built once at startup; the HTTP layer only reads it.
#[derive(Clone)]
pub struct Config {
    /// `$ORBIT_HOME`: sessions live at `<home>/sessions/<id>`.
    pub home: PathBuf,
    /// The bearer token. Never logged, never written to disk, never echoed in an error.
    pub token: String,
    /// The address to bind.
    pub listen: SocketAddr,
    /// Where the built static UI lives, if it exists.
    pub ui_dist: PathBuf,
    /// Which launcher (if any) this deployment has, and its settings.
    pub launcher: LauncherSettings,
}

/// Debug prints everything but the token: a `dbg!` or a log line must never leak the one
/// secret this process holds.
impl std::fmt::Debug for Config {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Config")
            .field("home", &self.home)
            .field("token", &"<redacted>")
            .field("listen", &self.listen)
            .field("ui_dist", &self.ui_dist)
            .field("launcher", &self.launcher)
            .finish()
    }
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
        let launcher = read_launcher(&get)?;

        Ok(Self {
            home,
            token,
            listen,
            ui_dist,
            launcher,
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

/// Parse the launcher settings, defaulting to `none`.
///
/// Starting sessions is opt-in, so an unset or empty `ORBIT_LAUNCHER` means no launcher
/// rather than the local one. A local launcher without a key file would start a gateway
/// that cannot talk to a provider, so that combination is refused at startup instead of
/// failing at the first request.
fn read_launcher(get: &impl Fn(&str) -> Option<String>) -> Result<LauncherSettings> {
    let raw = get(LAUNCHER_VAR).unwrap_or_default();
    let value = raw.trim().to_ascii_lowercase();
    let backend = match value.as_str() {
        "" | "none" => LauncherBackend::None,
        "local" => LauncherBackend::Local,
        other => {
            return Err(anyhow!(
                "{LAUNCHER_VAR} must be `none` or `local`, got {other:?}.\n\n\
                 `none` (the default) keeps a read-only deployment: the console shows and \
                 messages sessions but answers 501 to POST /api/sessions.\n\
                 `local` starts one container pair per session through {LAUNCHER_CMD_VAR} \
                 (default {DEFAULT_LAUNCHER_CMD}) and needs {PROVIDER_KEY_FILE_VAR}."
            ))
        }
    };

    let command =
        non_empty(get(LAUNCHER_CMD_VAR)).unwrap_or_else(|| DEFAULT_LAUNCHER_CMD.to_string());
    let image =
        non_empty(get(LAUNCHER_IMAGE_VAR)).unwrap_or_else(|| DEFAULT_LAUNCHER_IMAGE.to_string());
    let provider_key_file = non_empty(get(PROVIDER_KEY_FILE_VAR)).map(PathBuf::from);

    if backend == LauncherBackend::Local && provider_key_file.is_none() {
        return Err(anyhow!(
            "{LAUNCHER_VAR}=local needs {PROVIDER_KEY_FILE_VAR}.\n\n\
             The file holds the provider key for the session's gateway sidecar. Only the \
             gateway container receives it; the agent container never does, so the model's \
             commands cannot read it. Point the variable at a file only the console (and \
             the operator) can read:\n\n    \
             export {PROVIDER_KEY_FILE_VAR}=/run/secrets/orbit-provider-key\n\n\
             It is read at launch time and never printed, logged or written by the console."
        ));
    }

    Ok(LauncherSettings {
        backend,
        command,
        image,
        provider_key_file,
    })
}

/// A trimmed, non-empty value, or `None`.
fn non_empty(value: Option<String>) -> Option<String> {
    value
        .map(|raw| raw.trim().to_string())
        .filter(|trimmed| !trimmed.is_empty())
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

    #[test]
    fn the_launcher_defaults_to_none() {
        let config = parse(&[(TOKEN_VAR, "t")]).unwrap();
        assert_eq!(config.launcher.backend, LauncherBackend::None);
        assert_eq!(config.launcher.command, DEFAULT_LAUNCHER_CMD);
        assert_eq!(config.launcher.image, DEFAULT_LAUNCHER_IMAGE);
        assert_eq!(config.launcher.provider_key_file, None);

        // An empty value means the default, not "start local sessions".
        let config = parse(&[(TOKEN_VAR, "t"), (LAUNCHER_VAR, "  ")]).unwrap();
        assert_eq!(config.launcher.backend, LauncherBackend::None);
    }

    #[test]
    fn local_parses_its_command_image_and_key_file() {
        let config = parse(&[
            (TOKEN_VAR, "t"),
            (LAUNCHER_VAR, " LOCAL "),
            (LAUNCHER_CMD_VAR, " /usr/local/bin/podman "),
            (LAUNCHER_IMAGE_VAR, " freeorbit:test "),
            (PROVIDER_KEY_FILE_VAR, "/run/secrets/key\n"),
        ])
        .unwrap();
        assert_eq!(config.launcher.backend, LauncherBackend::Local);
        assert_eq!(config.launcher.command, "/usr/local/bin/podman");
        assert_eq!(config.launcher.image, "freeorbit:test");
        assert_eq!(
            config.launcher.provider_key_file,
            Some(PathBuf::from("/run/secrets/key"))
        );
    }

    #[test]
    fn local_without_a_key_file_fails_closed() {
        let error = parse(&[(TOKEN_VAR, "t"), (LAUNCHER_VAR, "local")])
            .unwrap_err()
            .to_string();
        assert!(error.contains(PROVIDER_KEY_FILE_VAR), "{error}");
        assert!(
            error.contains("never"),
            "it must say the agent never receives the key: {error}"
        );
    }

    #[test]
    fn an_unknown_launcher_names_the_variable_and_the_two_values() {
        let error = parse(&[(TOKEN_VAR, "t"), (LAUNCHER_VAR, "kubernetes")])
            .unwrap_err()
            .to_string();
        assert!(error.contains(LAUNCHER_VAR));
        assert!(error.contains("none") && error.contains("local"), "{error}");
    }

    #[test]
    fn debug_never_prints_the_token() {
        let config = parse(&[(TOKEN_VAR, "s3cret-token")]).unwrap();
        let debug = format!("{config:?}");
        assert!(
            !debug.contains("s3cret-token"),
            "Config's Debug must redact the token: {debug}"
        );
        assert!(debug.contains("redacted"), "{debug}");
    }
}
