//! Startup configuration, read from the environment once and then passed around.
//!
//! The one non-negotiable rule lives here: **no token, no process**. A console that came up
//! without `ORBIT_CONSOLE_TOKEN` would be an open control plane on whatever interface it
//! bound (or, at best, an unusable one), so an unset, blank or malformed token is a startup
//! failure with instructions rather than a warning or a generated default.
//!
//! Nothing here reads a provider credential. This module parses only the *path* of the file a
//! configured launcher hands to a session's gateway container ([`PROVIDER_KEY_FILE_VAR`]) and
//! the *name* of a Secret ([`LAUNCHER_KEY_SECRET_VAR`]); the contents are read at launch time
//! by `launcher::LocalLauncher` / `launcher::K8sLauncher`, are never logged or written, and
//! never reach the agent container (ADR 0006: the gateway is the only holder).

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

/// The command a launch backend shells out to: `podman` for `local`, `kubectl` for `k8s`.
///
/// Both backends execute a command, not a client library; see the module docs in
/// `launcher.rs` and ADR 0006.
pub const LAUNCHER_CMD_VAR: &str = "ORBIT_LAUNCHER_CMD";

/// The image a launched session runs (`freeorbit:dev` by default, both backends).
pub const LAUNCHER_IMAGE_VAR: &str = "ORBIT_LAUNCHER_IMAGE";

/// The Kubernetes namespace to create a session Pod in (`--namespace` on every `kubectl`).
///
/// Unset means the current context's namespace, exactly as a bare `kubectl create` would.
pub const LAUNCHER_NAMESPACE_VAR: &str = "ORBIT_LAUNCHER_NAMESPACE";

/// The name of an existing Secret whose data key holds the provider key.
///
/// When set it takes precedence over [`PROVIDER_KEY_FILE_VAR`]: the Pod spec references the
/// Secret (`secretKeyRef`) and the console never reads the key at all. The Secret must live
/// in [`LAUNCHER_NAMESPACE_VAR`] (or the current namespace) and have one data key,
/// [`crate::launcher::KEY_SECRET_FIELD`].
pub const LAUNCHER_KEY_SECRET_VAR: &str = "ORBIT_LAUNCHER_KEY_SECRET";

/// The `imagePullPolicy` for a session Pod: `Always`, `IfNotPresent` (default) or `Never`.
pub const LAUNCHER_PULL_POLICY_VAR: &str = "ORBIT_LAUNCHER_PULL_POLICY";

/// CPU request for a session Pod's agent container (`250m` by default for `k8s`).
pub const LAUNCHER_CPU_REQUEST_VAR: &str = "ORBIT_LAUNCHER_CPU_REQUEST";

/// CPU limit for a session Pod's agent container (`2` by default for `k8s`).
pub const LAUNCHER_CPU_LIMIT_VAR: &str = "ORBIT_LAUNCHER_CPU_LIMIT";

/// Memory request for a session Pod's agent container (`256Mi` by default for `k8s`).
pub const LAUNCHER_MEMORY_REQUEST_VAR: &str = "ORBIT_LAUNCHER_MEMORY_REQUEST";

/// Memory limit for a session Pod's agent container (`2Gi` by default for `k8s`).
pub const LAUNCHER_MEMORY_LIMIT_VAR: &str = "ORBIT_LAUNCHER_MEMORY_LIMIT";

/// A ConfigMap to mount read-only at `/skills` instead of an emptyDir.
///
/// The skills catalog is plain text; a ConfigMap is how a cluster ships it. Unset means an
/// empty emptyDir, which is the safe default (no catalog).
pub const LAUNCHER_SKILLS_CONFIGMAP_VAR: &str = "ORBIT_LAUNCHER_SKILLS_CONFIGMAP";

/// A ConfigMap to mount read-only at `/mcp` instead of an emptyDir (the `catalog.json`).
pub const LAUNCHER_MCP_CONFIGMAP_VAR: &str = "ORBIT_LAUNCHER_MCP_CONFIGMAP";

/// A file holding the provider key that the *gateway* sidecar of a launched session gets.
///
/// Only the gateway container receives this value; the agent container never does. The
/// console reads the file at launch time and hands it to the runtime's own environment (it
/// is never put on a command line, logged or written anywhere). Required when
/// `ORBIT_LAUNCHER=local`.
pub const PROVIDER_KEY_FILE_VAR: &str = "ORBIT_PROVIDER_KEY_FILE";

/// The default container runtime command for `ORBIT_LAUNCHER=local`.
pub const DEFAULT_LAUNCHER_CMD: &str = "podman";

/// The default Kubernetes command for `ORBIT_LAUNCHER=k8s`.
pub const DEFAULT_KUBECTL_CMD: &str = "kubectl";

/// The default image for a launched session.
pub const DEFAULT_LAUNCHER_IMAGE: &str = "freeorbit:dev";

/// The default `imagePullPolicy` for a session Pod.
pub const DEFAULT_PULL_POLICY: &str = "IfNotPresent";

/// The default CPU request for a session Pod's agent container.
pub const DEFAULT_CPU_REQUEST: &str = "250m";

/// The default CPU limit for a session Pod's agent container.
pub const DEFAULT_CPU_LIMIT: &str = "2";

/// The default memory request for a session Pod's agent container.
pub const DEFAULT_MEMORY_REQUEST: &str = "256Mi";

/// The default memory limit for a session Pod's agent container.
pub const DEFAULT_MEMORY_LIMIT: &str = "2Gi";

/// Which launcher the console was configured with.
///
/// This is deliberately a tiny enum in `config`: the API uses it to answer 501 for `none`
/// without having to ask the launcher object, and the HTTP layer and the launcher can never
/// disagree about which backend was requested.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LauncherBackend {
    /// No session can be started here; the console is read-mostly (the default).
    None,
    /// One container pair per session, started through `ORBIT_LAUNCHER_CMD` (podman).
    Local,
    /// One Pod per session, created/deleted through `ORBIT_LAUNCHER_CMD` (kubectl).
    K8s,
}

impl LauncherBackend {
    /// The name the API and the startup banner use.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Local => "local",
            Self::K8s => "k8s",
        }
    }
}

/// The launcher part of the configuration: which backend, and the knobs that backend needs.
///
/// The first four fields are shared by `local` and `k8s`; the rest are only read by
/// `K8sLauncher`, and the `local` backend leaves them at their defaults. Keeping one struct
/// (rather than an enum of settings) keeps `Config` simple and lets a test construct exactly
/// the fields it means to exercise.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LauncherSettings {
    pub backend: LauncherBackend,
    /// The backend's command: `podman` for `local`, `kubectl` for `k8s`.
    pub command: String,
    /// The image a session container/Pod runs.
    pub image: String,
    /// The file the gateway's provider key is read from. Never its contents, only the path.
    pub provider_key_file: Option<PathBuf>,
    /// The namespace a session Pod is created in (`None` = the current context's).
    pub namespace: Option<String>,
    /// An existing Secret holding the provider key; takes precedence over the key file.
    pub key_secret: Option<String>,
    /// The Pod's `imagePullPolicy`.
    pub image_pull_policy: String,
    /// CPU request for the agent container.
    pub cpu_request: String,
    /// CPU limit for the agent container.
    pub cpu_limit: String,
    /// Memory request for the agent container.
    pub memory_request: String,
    /// Memory limit for the agent container.
    pub memory_limit: String,
    /// A ConfigMap to mount at `/skills` (read-only) instead of an emptyDir.
    pub skills_config_map: Option<String>,
    /// A ConfigMap to mount at `/mcp` (read-only) instead of an emptyDir.
    pub mcp_config_map: Option<String>,
}

impl Default for LauncherSettings {
    fn default() -> Self {
        Self {
            backend: LauncherBackend::None,
            command: DEFAULT_LAUNCHER_CMD.to_string(),
            image: DEFAULT_LAUNCHER_IMAGE.to_string(),
            provider_key_file: None,
            namespace: None,
            key_secret: None,
            image_pull_policy: DEFAULT_PULL_POLICY.to_string(),
            cpu_request: DEFAULT_CPU_REQUEST.to_string(),
            cpu_limit: DEFAULT_CPU_LIMIT.to_string(),
            memory_request: DEFAULT_MEMORY_REQUEST.to_string(),
            memory_limit: DEFAULT_MEMORY_LIMIT.to_string(),
            skills_config_map: None,
            mcp_config_map: None,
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
/// rather than the local one. Both real backends need a provider key for the gateway
/// sidecar, and a launcher without one would start a gateway that cannot talk to a
/// provider; that is refused at startup instead of failing at the first request.
fn read_launcher(get: &impl Fn(&str) -> Option<String>) -> Result<LauncherSettings> {
    let raw = get(LAUNCHER_VAR).unwrap_or_default();
    let value = raw.trim().to_ascii_lowercase();
    let backend = match value.as_str() {
        "" | "none" => LauncherBackend::None,
        "local" => LauncherBackend::Local,
        "k8s" => LauncherBackend::K8s,
        other => {
            return Err(anyhow!(
                "{LAUNCHER_VAR} must be `none`, `local` or `k8s`, got {other:?}.\n\n\
                 `none` (the default) keeps a read-only deployment: the console shows and \
                 messages sessions but answers 501 to POST /api/sessions.\n\
                 `local` starts one container pair per session through {LAUNCHER_CMD_VAR} \
                 (default {DEFAULT_LAUNCHER_CMD}) and needs {PROVIDER_KEY_FILE_VAR}.\n\
                 `k8s` creates one Pod per session through {LAUNCHER_CMD_VAR} (default \
                 {DEFAULT_KUBECTL_CMD}) and needs either {PROVIDER_KEY_FILE_VAR} or \
                 {LAUNCHER_KEY_SECRET_VAR}."
            ))
        }
    };

    let default_command = if backend == LauncherBackend::K8s {
        DEFAULT_KUBECTL_CMD
    } else {
        DEFAULT_LAUNCHER_CMD
    };
    let command = non_empty(get(LAUNCHER_CMD_VAR)).unwrap_or_else(|| default_command.to_string());
    let image =
        non_empty(get(LAUNCHER_IMAGE_VAR)).unwrap_or_else(|| DEFAULT_LAUNCHER_IMAGE.to_string());
    let provider_key_file = non_empty(get(PROVIDER_KEY_FILE_VAR)).map(PathBuf::from);
    let key_secret = non_empty(get(LAUNCHER_KEY_SECRET_VAR));
    let namespace = non_empty(get(LAUNCHER_NAMESPACE_VAR));
    let image_pull_policy =
        non_empty(get(LAUNCHER_PULL_POLICY_VAR)).unwrap_or_else(|| DEFAULT_PULL_POLICY.to_string());
    let cpu_request =
        non_empty(get(LAUNCHER_CPU_REQUEST_VAR)).unwrap_or_else(|| DEFAULT_CPU_REQUEST.to_string());
    let cpu_limit =
        non_empty(get(LAUNCHER_CPU_LIMIT_VAR)).unwrap_or_else(|| DEFAULT_CPU_LIMIT.to_string());
    let memory_request = non_empty(get(LAUNCHER_MEMORY_REQUEST_VAR))
        .unwrap_or_else(|| DEFAULT_MEMORY_REQUEST.to_string());
    let memory_limit = non_empty(get(LAUNCHER_MEMORY_LIMIT_VAR))
        .unwrap_or_else(|| DEFAULT_MEMORY_LIMIT.to_string());
    let skills_config_map = non_empty(get(LAUNCHER_SKILLS_CONFIGMAP_VAR));
    let mcp_config_map = non_empty(get(LAUNCHER_MCP_CONFIGMAP_VAR));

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
    if backend == LauncherBackend::K8s && provider_key_file.is_none() && key_secret.is_none() {
        return Err(anyhow!(
            "{LAUNCHER_VAR}=k8s needs a provider key for each session's gateway container. \
             Configure one of:\n\n    \
             export {PROVIDER_KEY_FILE_VAR}=/run/secrets/orbit-provider-key\n\
             # or let the Pod reference a Secret that already holds it:\n    \
             export {LAUNCHER_KEY_SECRET_VAR}=freeorbit-credentials\n\n\
             With {PROVIDER_KEY_FILE_VAR} the console reads the file at launch time and puts \
             its contents into the Pod spec it sends to `kubectl` on stdin (never on a \
             command line, never in a log). With {LAUNCHER_KEY_SECRET_VAR} the console never \
             reads the key at all: it writes a `secretKeyRef` and the kubelet mounts it into \
             the gateway container only. Either way the agent container never receives it."
        ));
    }

    Ok(LauncherSettings {
        backend,
        command,
        image,
        provider_key_file,
        namespace,
        key_secret,
        image_pull_policy,
        cpu_request,
        cpu_limit,
        memory_request,
        memory_limit,
        skills_config_map,
        mcp_config_map,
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
    fn an_unknown_launcher_names_the_variable_and_the_three_values() {
        let error = parse(&[(TOKEN_VAR, "t"), (LAUNCHER_VAR, "nomad")])
            .unwrap_err()
            .to_string();
        assert!(error.contains(LAUNCHER_VAR));
        assert!(
            error.contains("none") && error.contains("local") && error.contains("k8s"),
            "{error}"
        );
    }

    #[test]
    fn k8s_parses_its_defaults() {
        let config = parse(&[
            (TOKEN_VAR, "t"),
            (LAUNCHER_VAR, " K8S "),
            (PROVIDER_KEY_FILE_VAR, "/run/secrets/key"),
        ])
        .unwrap();
        assert_eq!(config.launcher.backend, LauncherBackend::K8s);
        assert_eq!(config.launcher.command, DEFAULT_KUBECTL_CMD);
        assert_eq!(config.launcher.image, DEFAULT_LAUNCHER_IMAGE);
        assert_eq!(config.launcher.image_pull_policy, DEFAULT_PULL_POLICY);
        assert_eq!(config.launcher.cpu_request, DEFAULT_CPU_REQUEST);
        assert_eq!(config.launcher.cpu_limit, DEFAULT_CPU_LIMIT);
        assert_eq!(config.launcher.memory_request, DEFAULT_MEMORY_REQUEST);
        assert_eq!(config.launcher.memory_limit, DEFAULT_MEMORY_LIMIT);
        assert_eq!(config.launcher.namespace, None);
        assert_eq!(config.launcher.key_secret, None);
        assert_eq!(config.launcher.skills_config_map, None);
        assert_eq!(config.launcher.mcp_config_map, None);
        // `k8s` is not `local`: the configured runtime command defaults to kubectl.
        assert_eq!(LauncherBackend::K8s.as_str(), "k8s");
    }

    #[test]
    fn k8s_parses_the_secret_namespace_and_resource_knobs() {
        let config = parse(&[
            (TOKEN_VAR, "t"),
            (LAUNCHER_VAR, "k8s"),
            (LAUNCHER_CMD_VAR, "/usr/local/bin/kubectl"),
            (LAUNCHER_IMAGE_VAR, "freeorbit:test"),
            (LAUNCHER_KEY_SECRET_VAR, "freeorbit-credentials"),
            (LAUNCHER_NAMESPACE_VAR, "sessions"),
            (LAUNCHER_PULL_POLICY_VAR, "Always"),
            (LAUNCHER_CPU_REQUEST_VAR, "100m"),
            (LAUNCHER_CPU_LIMIT_VAR, "1"),
            (LAUNCHER_MEMORY_REQUEST_VAR, "64Mi"),
            (LAUNCHER_MEMORY_LIMIT_VAR, "512Mi"),
            (LAUNCHER_SKILLS_CONFIGMAP_VAR, "freeorbit-skills"),
            (LAUNCHER_MCP_CONFIGMAP_VAR, "freeorbit-mcp"),
        ])
        .unwrap();
        assert_eq!(config.launcher.command, "/usr/local/bin/kubectl");
        assert_eq!(config.launcher.image, "freeorbit:test");
        assert_eq!(
            config.launcher.key_secret.as_deref(),
            Some("freeorbit-credentials")
        );
        assert_eq!(config.launcher.namespace.as_deref(), Some("sessions"));
        assert_eq!(config.launcher.image_pull_policy, "Always");
        assert_eq!(config.launcher.cpu_request, "100m");
        assert_eq!(config.launcher.cpu_limit, "1");
        assert_eq!(config.launcher.memory_request, "64Mi");
        assert_eq!(config.launcher.memory_limit, "512Mi");
        assert_eq!(
            config.launcher.skills_config_map.as_deref(),
            Some("freeorbit-skills")
        );
        assert_eq!(
            config.launcher.mcp_config_map.as_deref(),
            Some("freeorbit-mcp")
        );
    }

    #[test]
    fn k8s_without_any_key_source_fails_closed() {
        let error = parse(&[(TOKEN_VAR, "t"), (LAUNCHER_VAR, "k8s")])
            .unwrap_err()
            .to_string();
        assert!(error.contains(PROVIDER_KEY_FILE_VAR), "{error}");
        assert!(error.contains(LAUNCHER_KEY_SECRET_VAR), "{error}");
        assert!(
            error.contains("agent container never receives it"),
            "it must say the agent never receives the key: {error}"
        );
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
