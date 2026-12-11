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

/// A PersistentVolumeClaim for the session record (`/state`) instead of an `emptyDir`.
///
/// Without it, a session Pod's record — transcript, meta, logs — dies with the Pod, so the
/// console cannot show the session and nobody can read it afterwards. With it, the record
/// outlives the Pod exactly as it does in the single-host deployment.
pub const LAUNCHER_STATE_PVC_VAR: &str = "ORBIT_LAUNCHER_STATE_PVC";

/// A PersistentVolumeClaim for the gateway's usage ledger (`/audit`) instead of an `emptyDir`.
///
/// The ledger is the authoritative record of what a session spent. An `emptyDir` makes that
/// claim false for Kubernetes sessions: the record disappears when the Pod does.
pub const LAUNCHER_AUDIT_PVC_VAR: &str = "ORBIT_LAUNCHER_AUDIT_PVC";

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

// --- multi-user authentication ------------------------------------------------------------
//
// `ORBIT_CONSOLE_AUTH` picks the identity source; every mode turns into one
// [`crate::auth::Identity`] and the rest of the console is written against that. The modes are
// deliberately narrow: the console sits behind a proxy or on loopback, and it verifies who the
// caller is rather than storing a user database.

/// The identity mode: `token` (the default, one shared bearer token), `header` (a trusted
/// proxy's `X-Forwarded-User`) or `jwt` (an HS256 token from an SSO issuer).
pub const AUTH_VAR: &str = "ORBIT_CONSOLE_AUTH";

/// Token mode: the user name the single shared token stands for (`operator` by default).
///
/// Token mode is a single-user deployment: the identity is always this name and always an
/// administrator, which is exactly the behaviour the console had before multi-user existed.
pub const TOKEN_USER_VAR: &str = "ORBIT_CONSOLE_TOKEN_USER";

/// Header mode: which request header carries the authenticated user (`X-Forwarded-User`).
///
/// Only honoured when the console listens on loopback: trusting a header on a reachable
/// socket would be delegating authentication to the network.
pub const USER_HEADER_VAR: &str = "ORBIT_CONSOLE_USER_HEADER";

/// Header mode: an optional shared secret the proxy must also send.
pub const PROXY_SECRET_VAR: &str = "ORBIT_CONSOLE_PROXY_SECRET";

/// Header mode: the header carrying [`PROXY_SECRET_VAR`] (`X-Proxy-Secret`).
pub const PROXY_SECRET_HEADER_VAR: &str = "ORBIT_CONSOLE_PROXY_SECRET_HEADER";

/// Header mode: an optional user who is an administrator (`ORBIT_CONSOLE_ADMIN_USER`).
///
/// Header mode trusts the proxy for authentication, not for roles. The proxy cannot promote
/// anyone: the one administrator, when a deployment needs one, comes from the console's own
/// configuration. Unset means no administrator in header mode.
pub const ADMIN_USER_VAR: &str = "ORBIT_CONSOLE_ADMIN_USER";

/// JWT mode: the HS256 shared secret (`ORBIT_CONSOLE_JWT_SECRET`).
pub const JWT_SECRET_VAR: &str = "ORBIT_CONSOLE_JWT_SECRET";

/// JWT mode: a JWKS/PEM file for RS256. Accepted as configuration but **refused at startup**
/// in this build: Phase 1 verifies HS256 only (see `src/jwt.rs` and `docs/multi-user.md`).
pub const JWT_JWKS_FILE_VAR: &str = "ORBIT_CONSOLE_JWT_JWKS_FILE";

/// JWT mode: when set, the token's `iss` must equal this.
pub const JWT_ISSUER_VAR: &str = "ORBIT_CONSOLE_JWT_ISSUER";

/// JWT mode: when set, the token's `aud` must contain this.
pub const JWT_AUDIENCE_VAR: &str = "ORBIT_CONSOLE_JWT_AUDIENCE";

/// JWT mode: the role that makes an identity an administrator (`admin` by default).
pub const ADMIN_ROLE_VAR: &str = "ORBIT_CONSOLE_ADMIN_ROLE";

/// The default header a proxy is expected to set (header mode).
pub const DEFAULT_USER_HEADER: &str = "X-Forwarded-User";

/// The default header carrying the optional proxy secret (header mode).
pub const DEFAULT_PROXY_SECRET_HEADER: &str = "X-Proxy-Secret";

/// The default identity in token mode: the single-user deployment the console always had.
pub const DEFAULT_TOKEN_USER: &str = "operator";

/// The default role that grants administrator rights (JWT mode).
pub const DEFAULT_ADMIN_ROLE: &str = "admin";

/// The shortest HS256 secret accepted. RFC 7518 recommends a key at least as long as the
/// hash output (32 bytes); 16 is the floor below which a human-chosen secret is almost
/// certainly guessable, and a JWT secret is the whole perimeter of `jwt` mode.
pub const MIN_JWT_SECRET_BYTES: usize = 16;

// --- quotas and retention -----------------------------------------------------------------

/// The maximum number of concurrently active sessions one owner may have (0 = unlimited).
pub const MAX_SESSIONS_VAR: &str = "ORBIT_MAX_SESSIONS_PER_OWNER";

/// The maximum spend one owner may have on record before a new launch is refused
/// (0 = unlimited). Read from the gateway's usage ledger, which must carry the optional
/// `owner` field for this to mean anything.
pub const MAX_SPEND_VAR: &str = "ORBIT_MAX_SPEND_USD_PER_OWNER";

/// How many days a disposable workspace copy under `$ORBIT_HOME/ephemeral/` is kept
/// (0 = never prune). Session records under `sessions/` are never pruned.
pub const RETENTION_DAYS_VAR: &str = "ORBIT_RETENTION_DAYS";

/// The gateway's authoritative usage ledger, as the console reads it for the spend quota.
///
/// This is the same variable the gateway writes with; when unset the console reads
/// `$ORBIT_HOME/audit/usage.jsonl`.
pub const AUDIT_FILE_VAR: &str = "ORBIT_AUDIT_FILE";

/// How often the retention sweep runs after the startup one: every 6 hours.
pub const RETENTION_INTERVAL_SECS: u64 = 6 * 60 * 60;

/// Which identity source the console was configured with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthMode {
    /// One shared bearer token; the identity is `ORBIT_CONSOLE_TOKEN_USER` and an admin.
    Token,
    /// A trusted proxy's user header; loopback listeners only.
    Header,
    /// An HS256 JWT from an SSO issuer.
    Jwt,
}

impl AuthMode {
    /// The name the startup banner and the deployment docs use.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Token => "token",
            Self::Header => "header",
            Self::Jwt => "jwt",
        }
    }
}

/// Everything `ORBIT_CONSOLE_AUTH` selects: the mode and the settings that mode needs.
///
/// One struct rather than an enum of settings keeps `Config` (and every test that builds one)
/// simple: a test sets the mode and the two fields it exercises, and the rest stay at their
/// defaults. The Debug implementation redacts every secret.
#[derive(Clone, PartialEq, Eq)]
pub struct AuthSettings {
    pub mode: AuthMode,
    /// The shared bearer token (`token` mode). Empty in the other modes; never logged.
    pub token: String,
    /// `token` mode: the user name the token stands for.
    pub token_user: String,
    /// `header` mode: the header carrying the authenticated user.
    pub user_header: String,
    /// `header` mode: an optional shared secret the proxy must send as well.
    pub proxy_secret: Option<String>,
    /// `header` mode: the header carrying that secret.
    pub proxy_secret_header: String,
    /// `header` mode: an optional user who is an administrator.
    pub admin_user: Option<String>,
    /// `jwt` mode: the HS256 shared secret.
    pub jwt_secret: Option<String>,
    /// `jwt` mode: the expected `iss`, when configured.
    pub jwt_issuer: Option<String>,
    /// `jwt` mode: the required `aud` entry, when configured.
    pub jwt_audience: Option<String>,
    /// `jwt` mode: the role that grants administrator rights.
    pub admin_role: String,
}

impl Default for AuthSettings {
    fn default() -> Self {
        Self {
            mode: AuthMode::Token,
            token: String::new(),
            token_user: DEFAULT_TOKEN_USER.to_string(),
            user_header: DEFAULT_USER_HEADER.to_string(),
            proxy_secret: None,
            proxy_secret_header: DEFAULT_PROXY_SECRET_HEADER.to_string(),
            admin_user: None,
            jwt_secret: None,
            jwt_issuer: None,
            jwt_audience: None,
            admin_role: DEFAULT_ADMIN_ROLE.to_string(),
        }
    }
}

impl AuthSettings {
    /// Token mode: one token, the given user name, administrator.
    pub fn token_mode(token: impl Into<String>) -> Self {
        Self {
            token: token.into(),
            ..Self::default()
        }
    }

    /// Token mode with a named user (the single-user deployment's identity).
    pub fn token_mode_for(token: impl Into<String>, user: impl Into<String>) -> Self {
        Self {
            token: token.into(),
            token_user: user.into(),
            ..Self::default()
        }
    }

    /// Header mode: trust `user_header` on a loopback listener, with no proxy secret.
    pub fn header_mode(user_header: impl Into<String>) -> Self {
        Self {
            mode: AuthMode::Header,
            user_header: user_header.into(),
            ..Self::default()
        }
    }

    /// Header mode with the optional shared secret and administrator.
    pub fn header_mode_with(
        user_header: impl Into<String>,
        proxy_secret: Option<String>,
        proxy_secret_header: impl Into<String>,
        admin_user: Option<String>,
    ) -> Self {
        Self {
            mode: AuthMode::Header,
            user_header: user_header.into(),
            proxy_secret,
            proxy_secret_header: proxy_secret_header.into(),
            admin_user,
            ..Self::default()
        }
    }

    /// JWT mode: verify HS256 tokens against `secret`.
    pub fn jwt_hs256(secret: impl Into<String>) -> Self {
        Self {
            mode: AuthMode::Jwt,
            jwt_secret: Some(secret.into()),
            ..Self::default()
        }
    }
}

impl std::fmt::Debug for AuthSettings {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AuthSettings")
            .field("mode", &self.mode)
            .field(
                "token",
                &if self.token.is_empty() {
                    "<unset>"
                } else {
                    "<redacted>"
                },
            )
            .field("token_user", &self.token_user)
            .field("user_header", &self.user_header)
            .field(
                "proxy_secret",
                &if self.proxy_secret.is_some() {
                    "<redacted>"
                } else {
                    "<unset>"
                },
            )
            .field("proxy_secret_header", &self.proxy_secret_header)
            .field("admin_user", &self.admin_user)
            .field(
                "jwt_secret",
                &if self.jwt_secret.is_some() {
                    "<redacted>"
                } else {
                    "<unset>"
                },
            )
            .field("jwt_issuer", &self.jwt_issuer)
            .field("jwt_audience", &self.jwt_audience)
            .field("admin_role", &self.admin_role)
            .finish()
    }
}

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
    /// A claim for `/state` when the backend is `k8s`: the record outlives the Pod.
    pub state_pvc: Option<String>,
    /// A claim for `/audit` when the backend is `k8s`: the ledger outlives the Pod.
    pub audit_pvc: Option<String>,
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
            state_pvc: None,
            audit_pvc: None,
        }
    }
}

/// Everything the process needs to run. Built once at startup; the HTTP layer only reads it.
#[derive(Clone)]
pub struct Config {
    /// `$ORBIT_HOME`: sessions live at `<home>/sessions/<id>`.
    pub home: PathBuf,
    /// How callers are authenticated and which identity they get. Holds the one secret of
    /// `token`/`jwt` mode; its Debug redacts every secret.
    pub auth: AuthSettings,
    /// The address to bind.
    pub listen: SocketAddr,
    /// Where the built static UI lives, if it exists.
    pub ui_dist: PathBuf,
    /// Which launcher (if any) this deployment has, and its settings.
    pub launcher: LauncherSettings,
    /// The maximum number of active sessions one owner may have (0 = unlimited).
    pub max_sessions_per_owner: u64,
    /// The spend ceiling per owner, in USD, read from the usage ledger (0 = unlimited).
    pub max_spend_usd_per_owner: f64,
    /// How many days an ephemeral workspace copy is kept (0 = never prune).
    pub retention_days: u64,
    /// The gateway's usage ledger the spend quota reads (`$ORBIT_AUDIT_FILE`, or
    /// `$ORBIT_HOME/audit/usage.jsonl`).
    pub audit_file: PathBuf,
}

/// Debug prints everything but the secrets: a `dbg!` or a log line must never leak the token,
/// the proxy secret or the JWT secret.
impl std::fmt::Debug for Config {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Config")
            .field("home", &self.home)
            .field("auth", &self.auth)
            .field("listen", &self.listen)
            .field("ui_dist", &self.ui_dist)
            .field("launcher", &self.launcher)
            .field("max_sessions_per_owner", &self.max_sessions_per_owner)
            .field("max_spend_usd_per_owner", &self.max_spend_usd_per_owner)
            .field("retention_days", &self.retention_days)
            .field("audit_file", &self.audit_file)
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

        let listen = read_listen(&get)?;
        let auth = read_auth(&get, listen)?;
        let ui_dist = get(UI_DIST_VAR)
            .filter(|value| !value.trim().is_empty())
            .map(|value| PathBuf::from(value.trim()))
            .unwrap_or_else(|| PathBuf::from(DEFAULT_UI_DIST));
        let launcher = read_launcher(&get)?;
        let max_sessions_per_owner = read_count(&get, MAX_SESSIONS_VAR)?;
        let max_spend_usd_per_owner = read_amount(&get, MAX_SPEND_VAR)?;
        let retention_days = read_count(&get, RETENTION_DAYS_VAR)?;
        let audit_file = non_empty(get(AUDIT_FILE_VAR))
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join("audit").join("usage.jsonl"));

        Ok(Self {
            home,
            auth,
            listen,
            ui_dist,
            launcher,
            max_sessions_per_owner,
            max_spend_usd_per_owner,
            retention_days,
            audit_file,
        })
    }
}

/// The identity mode and its settings, or a refusal that says how to fix it.
///
/// Each mode fails closed on its own terms: `token` needs a token, `header` needs a loopback
/// listener (a header is authentication only if nothing else can set it), `jwt` needs an HS256
/// secret. There is no mode that authenticates nobody.
fn read_auth(get: &impl Fn(&str) -> Option<String>, listen: SocketAddr) -> Result<AuthSettings> {
    let raw = get(AUTH_VAR).unwrap_or_default();
    let mode = match raw.trim().to_ascii_lowercase().as_str() {
        "" | "token" => AuthMode::Token,
        "header" => AuthMode::Header,
        "jwt" => AuthMode::Jwt,
        other => {
            return Err(anyhow!(
                "{AUTH_VAR} must be `token`, `header` or `jwt`, got {other:?}.\n\n\
                 `token` (the default) keeps the single-user console: one shared bearer token, \
                 every request is the same administrator.\n\
                 `header` trusts {USER_HEADER_VAR} (default {DEFAULT_USER_HEADER}) from a proxy \
                 on the same host; it is refused on a non-loopback listener.\n\
                 `jwt` verifies an HS256 JWT from {JWT_SECRET_VAR} and takes the user from \
                 `sub`."
            ))
        }
    };

    let mut settings = AuthSettings {
        mode,
        ..AuthSettings::default()
    };

    match mode {
        AuthMode::Token => {
            settings.token = read_token(get)?;
            settings.token_user = read_user_name(get, TOKEN_USER_VAR, DEFAULT_TOKEN_USER)?;
        }
        AuthMode::Header => {
            if !listen.ip().is_loopback() {
                return Err(anyhow!(header_non_loopback_message(listen)));
            }
            settings.user_header = read_header_name(get, USER_HEADER_VAR, DEFAULT_USER_HEADER)?;
            settings.proxy_secret = non_empty(get(PROXY_SECRET_VAR));
            settings.proxy_secret_header =
                read_header_name(get, PROXY_SECRET_HEADER_VAR, DEFAULT_PROXY_SECRET_HEADER)?;
            settings.admin_user = match non_empty(get(ADMIN_USER_VAR)) {
                Some(user) => {
                    validate_user_name(&user, ADMIN_USER_VAR)?;
                    Some(user)
                }
                None => None,
            };
            // Header mode has no bearer token. A stray ORBIT_CONSOLE_TOKEN is ignored rather
            // than half-honoured: the mode is the whole authentication decision.
            settings.token.clear();
        }
        AuthMode::Jwt => {
            let secret = non_empty(get(JWT_SECRET_VAR));
            let jwks_file = non_empty(get(JWT_JWKS_FILE_VAR));
            match (secret, jwks_file) {
                (Some(_), Some(_)) => {
                    return Err(anyhow!(
                        "configure only one of {JWT_SECRET_VAR} (HS256) and \
                         {JWT_JWKS_FILE_VAR} (RS256), not both.\n\n\
                         This build verifies HS256 only, so use {JWT_SECRET_VAR}."
                    ))
                }
                (None, Some(path)) => return Err(anyhow!(rs256_not_implemented_message(&path))),
                (None, None) => return Err(anyhow!(jwt_missing_secret_message())),
                (Some(secret), None) => {
                    if secret.as_bytes().len() < MIN_JWT_SECRET_BYTES {
                        return Err(anyhow!(
                            "{JWT_SECRET_VAR} is shorter than {MIN_JWT_SECRET_BYTES} bytes.\n\n\
                             The HS256 secret is the whole perimeter of `jwt` mode: anyone who \
                             knows it can mint a token for any user, including an administrator. \
                             RFC 7518 recommends at least 32 bytes (the SHA-256 output size). \
                             Generate one:\n\n    \
                             export {JWT_SECRET_VAR}=\"$(openssl rand -hex 32)\""
                        ));
                    }
                    settings.jwt_secret = Some(secret);
                }
            }
            settings.jwt_issuer = non_empty(get(JWT_ISSUER_VAR));
            settings.jwt_audience = non_empty(get(JWT_AUDIENCE_VAR));
            settings.admin_role =
                non_empty(get(ADMIN_ROLE_VAR)).unwrap_or_else(|| DEFAULT_ADMIN_ROLE.to_string());
            if settings.admin_role.trim().is_empty() {
                return Err(anyhow!("{ADMIN_ROLE_VAR} must not be blank"));
            }
            settings.token.clear();
        }
    }

    Ok(settings)
}

/// The refusal header mode gets on a reachable socket: trusting a header is delegating
/// authentication to the network.
fn header_non_loopback_message(listen: SocketAddr) -> String {
    format!(
        "{AUTH_VAR}=header is only allowed on a loopback listener, but {LISTEN_VAR} is \
         {listen}.\n\n\
         A header is authentication only when nothing but the trusted proxy can set it. On a \
         reachable socket, any client that can connect could send \
         `{DEFAULT_USER_HEADER}: alice` and become alice; the console would be an open control \
         plane with extra steps.\n\n\
         Do one of these instead:\n\n    \
         # 1. Bind loopback and let a proxy on the same host reach it\n    \
         export {LISTEN_VAR}=127.0.0.1:18991\n\n    \
         # 2. Keep the reachable listener and verify tokens instead of trusting a header\n    \
         export {AUTH_VAR}=token   # one shared bearer token\n    \
         # or\n    \
         export {AUTH_VAR}=jwt     # an SSO-issued HS256 JWT\n\n\
         If a proxy and the console share a Pod, binding 127.0.0.1 still works: the proxy \
         listens on the Pod address and forwards to loopback."
    )
}

/// RS256 is accepted as a configuration *name* but refused, honestly, in this build.
fn rs256_not_implemented_message(path: &str) -> String {
    format!(
        "{JWT_JWKS_FILE_VAR} is set to {path:?}, but this build verifies HS256 only: RS256 \
         (an asymmetric issuer, a PEM/JWKS key file, key rotation) is not implemented yet.\n\n\
         HS256 support means the deployment shares one secret with its issuer:\n\n    \
         export {JWT_SECRET_VAR}=\"$(openssl rand -hex 32)\"\n\n\
         An RS256 deployment needs a key file and a verifier library this crate does not \
         carry; it is listed as future work in docs/multi-user.md rather than half-built."
    )
}

fn jwt_missing_secret_message() -> String {
    format!(
        "{AUTH_VAR}=jwt needs {JWT_SECRET_VAR} (HS256).\n\n\
         The console verifies, it does not mint: the secret is the one the SSO issuer signs \
         with, and every token whose `sub` it names becomes that user. Generate one and share \
         it with the issuer over a secret channel, never in an image or a manifest:\n\n    \
         export {JWT_SECRET_VAR}=\"$(openssl rand -hex 32)\"\n\n\
         Optional: {JWT_ISSUER_VAR}, {JWT_AUDIENCE_VAR}, {ADMIN_ROLE_VAR}."
    )
}

/// A user name from an environment variable (a default when unset, a refusal when malformed).
fn read_user_name(
    get: &impl Fn(&str) -> Option<String>,
    variable: &str,
    default: &str,
) -> Result<String> {
    match non_empty(get(variable)) {
        Some(user) => {
            validate_user_name(&user, variable)?;
            Ok(user)
        }
        None => Ok(default.to_string()),
    }
}

/// A user name is bounded, non-blank and free of control characters.
///
/// It becomes a file's content (`<session>/owner`), an environment value passed to a session's
/// gateway (`ORBIT_LEDGER_OWNER`) and a launch-record field, so the bounds are not cosmetic:
/// a newline would forge an extra line in an append-only file, and an unbounded name would
/// make a launch record arbitrarily large.
pub fn validate_user_name(user: &str, source: &str) -> Result<()> {
    if user.trim().is_empty() {
        return Err(anyhow!("{source}: a user name must not be blank"));
    }
    if user.len() > crate::jwt::MAX_SUBJECT_BYTES {
        return Err(anyhow!(
            "{source}: a user name must be at most {} bytes, got {:?}",
            crate::jwt::MAX_SUBJECT_BYTES,
            user
        ));
    }
    if user.chars().any(char::is_control) {
        return Err(anyhow!(
            "{source}: a user name must not contain control characters (a newline would forge \
             a line in an append-only record), got {user:?}"
        ));
    }
    Ok(())
}

/// A header name from an environment variable, validated as an HTTP token (RFC 9110 §5.6.2).
fn read_header_name(
    get: &impl Fn(&str) -> Option<String>,
    variable: &str,
    default: &str,
) -> Result<String> {
    let name = non_empty(get(variable)).unwrap_or_else(|| default.to_string());
    if !is_header_name(&name) {
        return Err(anyhow!(
            "{variable} {name:?} is not a valid HTTP header name (letters, digits and \
             !#$%&'*+-.^_`|~ only, no spaces or colons). The default is {default}."
        ));
    }
    Ok(name)
}

/// RFC 9110's `token` production, which is what a header name is.
fn is_header_name(name: &str) -> bool {
    !name.is_empty()
        && name.chars().all(|character| {
            character.is_ascii_alphanumeric() || "!#$%&'*+-.^_`|~".contains(character)
        })
}

/// A non-negative count from the environment (unset/empty = 0 = "the feature is off").
fn read_count(get: &impl Fn(&str) -> Option<String>, variable: &str) -> Result<u64> {
    let Some(raw) = non_empty(get(variable)) else {
        return Ok(0);
    };
    raw.parse::<u64>().map_err(|error| {
        anyhow!(
            "{variable} must be a non-negative whole number (0 disables it), got {raw:?} \
             ({error})"
        )
    })
}

/// A non-negative dollar amount from the environment (unset/empty = 0 = unlimited).
fn read_amount(get: &impl Fn(&str) -> Option<String>, variable: &str) -> Result<f64> {
    let Some(raw) = non_empty(get(variable)) else {
        return Ok(0.0);
    };
    let value = raw.parse::<f64>().map_err(|error| {
        anyhow!("{variable} must be a non-negative number of USD (0 disables it), got {raw:?} ({error})")
    })?;
    if !value.is_finite() || value < 0.0 {
        return Err(anyhow!(
            "{variable} must be a finite, non-negative number of USD, got {raw:?}"
        ));
    }
    Ok(value)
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
    let state_pvc = non_empty(get(LAUNCHER_STATE_PVC_VAR));
    let audit_pvc = non_empty(get(LAUNCHER_AUDIT_PVC_VAR));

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
        state_pvc,
        audit_pvc,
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
        assert_eq!(config.auth.token, "s3cret-token");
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
    fn auth_defaults_to_the_single_user_token_behaviour() {
        let config = parse(&[(TOKEN_VAR, "s3cret")]).unwrap();
        assert_eq!(config.auth.mode, AuthMode::Token);
        assert_eq!(config.auth.mode.as_str(), "token");
        assert_eq!(config.auth.token, "s3cret");
        assert_eq!(config.auth.token_user, DEFAULT_TOKEN_USER);
        assert!(!config.max_sessions_per_owner > 0, "no quota by default");
        assert_eq!(config.max_spend_usd_per_owner, 0.0);
        assert_eq!(config.retention_days, 0);
        assert_eq!(
            config.audit_file,
            PathBuf::from(".orbit").join("audit").join("usage.jsonl")
        );

        // The token mode's user is configurable; an explicit `token` is the same as unset.
        let config = parse(&[
            (TOKEN_VAR, "s3cret"),
            (AUTH_VAR, "token"),
            (TOKEN_USER_VAR, "alice"),
        ])
        .unwrap();
        assert_eq!(config.auth.token_user, "alice");
    }

    #[test]
    fn header_mode_is_loopback_only_and_needs_no_bearer_token() {
        let error = parse(&[(AUTH_VAR, "header"), (LISTEN_VAR, "0.0.0.0:18991")])
            .unwrap_err()
            .to_string();
        assert!(error.contains("loopback"), "{error}");
        assert!(error.contains("trusting a header"), "{error}");
        assert!(
            error.contains(AUTH_VAR) && error.contains(LISTEN_VAR),
            "it names both variables: {error}"
        );

        // Loopback (v4 and v6) is accepted, and header mode does not need a token.
        for listen in ["127.0.0.1:18991", "[::1]:18991"] {
            let config = parse(&[(AUTH_VAR, "header"), (LISTEN_VAR, listen)]).unwrap();
            assert_eq!(config.auth.mode, AuthMode::Header);
            assert!(
                config.auth.token.is_empty(),
                "header mode has no bearer token"
            );
            assert_eq!(config.auth.user_header, DEFAULT_USER_HEADER);
            assert_eq!(config.auth.proxy_secret, None);
            assert_eq!(config.auth.proxy_secret_header, DEFAULT_PROXY_SECRET_HEADER);
            assert_eq!(config.auth.admin_user, None);
        }

        // The header names, the shared secret and the one administrator are configuration.
        let config = parse(&[
            (AUTH_VAR, " HEADER "),
            (USER_HEADER_VAR, " X-Authenticated-User "),
            (PROXY_SECRET_VAR, "shared"),
            (PROXY_SECRET_HEADER_VAR, "X-Edge-Secret"),
            (ADMIN_USER_VAR, "root"),
        ])
        .unwrap();
        assert_eq!(config.auth.user_header, "X-Authenticated-User");
        assert_eq!(config.auth.proxy_secret.as_deref(), Some("shared"));
        assert_eq!(config.auth.proxy_secret_header, "X-Edge-Secret");
        assert_eq!(config.auth.admin_user.as_deref(), Some("root"));
    }

    #[test]
    fn header_mode_refuses_a_malformed_header_name() {
        let error = parse(&[(AUTH_VAR, "header"), (USER_HEADER_VAR, "X Forwarded User")])
            .unwrap_err()
            .to_string();
        assert!(error.contains(USER_HEADER_VAR), "{error}");
        assert!(error.contains("header name"), "{error}");
    }

    #[test]
    fn jwt_mode_verifies_hs256_and_refuses_what_it_cannot_verify() {
        let secret = "0123456789abcdef0123456789abcdef";
        let config = parse(&[
            (AUTH_VAR, "jwt"),
            (JWT_SECRET_VAR, secret),
            (JWT_ISSUER_VAR, "https://sso.example"),
            (JWT_AUDIENCE_VAR, "console"),
            (ADMIN_ROLE_VAR, "operator"),
        ])
        .unwrap();
        assert_eq!(config.auth.mode, AuthMode::Jwt);
        assert_eq!(config.auth.jwt_secret.as_deref(), Some(secret));
        assert_eq!(
            config.auth.jwt_issuer.as_deref(),
            Some("https://sso.example")
        );
        assert_eq!(config.auth.jwt_audience.as_deref(), Some("console"));
        assert_eq!(config.auth.admin_role, "operator");
        assert!(config.auth.token.is_empty());
        assert_eq!(AuthMode::Jwt.as_str(), "jwt");

        // No secret: fail closed with instructions.
        let error = parse(&[(AUTH_VAR, "jwt")]).unwrap_err().to_string();
        assert!(error.contains(JWT_SECRET_VAR), "{error}");
        assert!(error.contains("openssl rand"), "{error}");

        // A too-short secret is refused: the secret is the whole perimeter.
        let error = parse(&[(AUTH_VAR, "jwt"), (JWT_SECRET_VAR, "short")])
            .unwrap_err()
            .to_string();
        assert!(error.contains("shorter"), "{error}");

        // RS256/JWKS is named but refused honestly in this build.
        let error = parse(&[
            (AUTH_VAR, "jwt"),
            (JWT_JWKS_FILE_VAR, "/etc/orbit/jwks.pem"),
        ])
        .unwrap_err()
        .to_string();
        assert!(error.contains("HS256 only"), "{error}");
        assert!(error.contains("RS256"), "{error}");

        // Both key sources is a configuration error, not a precedence guess.
        let error = parse(&[
            (AUTH_VAR, "jwt"),
            (JWT_SECRET_VAR, secret),
            (JWT_JWKS_FILE_VAR, "/etc/orbit/jwks.pem"),
        ])
        .unwrap_err()
        .to_string();
        assert!(error.contains("only one of"), "{error}");
    }

    #[test]
    fn an_unknown_auth_mode_names_the_three_modes() {
        let error = parse(&[(TOKEN_VAR, "t"), (AUTH_VAR, "sso")])
            .unwrap_err()
            .to_string();
        assert!(error.contains(AUTH_VAR), "{error}");
        for mode in ["token", "header", "jwt"] {
            assert!(error.contains(mode), "the message lists {mode}: {error}");
        }
        assert_eq!(AuthMode::Header.as_str(), "header");
    }

    #[test]
    fn quotas_and_retention_are_off_by_default_and_parse_their_variables() {
        let config = parse(&[(TOKEN_VAR, "t")]).unwrap();
        assert_eq!(config.max_sessions_per_owner, 0);
        assert_eq!(config.max_spend_usd_per_owner, 0.0);
        assert_eq!(config.retention_days, 0);

        let config = parse(&[
            (TOKEN_VAR, "t"),
            (MAX_SESSIONS_VAR, "3"),
            (MAX_SPEND_VAR, "12.5"),
            (RETENTION_DAYS_VAR, "30"),
            (AUDIT_FILE_VAR, "/var/lib/freeorbit/usage.jsonl"),
        ])
        .unwrap();
        assert_eq!(config.max_sessions_per_owner, 3);
        assert_eq!(config.max_spend_usd_per_owner, 12.5);
        assert_eq!(config.retention_days, 30);
        assert_eq!(
            config.audit_file,
            PathBuf::from("/var/lib/freeorbit/usage.jsonl")
        );

        for (variable, bad) in [
            (MAX_SESSIONS_VAR, "-1"),
            (MAX_SESSIONS_VAR, "many"),
            (RETENTION_DAYS_VAR, "1.5"),
            (MAX_SPEND_VAR, "-0.01"),
            (MAX_SPEND_VAR, "NaN"),
        ] {
            let error = parse(&[(TOKEN_VAR, "t"), (variable, bad)])
                .unwrap_err()
                .to_string();
            assert!(error.contains(variable), "{variable}={bad:?}: {error}");
        }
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
