//! Environment resolution for the MCP client.
//!
//! The model runs this binary inside the sandbox, so everything that decides *where* to
//! send a call is here and none of it is a credential: the gateway address, the catalog
//! path and the timeout. Server credentials (`LIMES_MCP_<SERVER>_KEY`) are read by the
//! gateway, never here; that is the point of the arrangement (ADR 0003).

/// The catalog the harness mounts read-only. Same default as the prompt names.
pub const DEFAULT_CATALOG: &str = "/mcp/catalog.json";

/// The gateway's documented default port (ADR 0003).
pub const DEFAULT_GATEWAY_PORT: u16 = 18990;

/// One minute: an MCP tool call is one upstream HTTP request, not a session.
pub const DEFAULT_TIMEOUT_MS: u64 = 60_000;

/// Look up an environment variable; a test supplies its own map.
pub type Lookup<'a> = &'a dyn Fn(&str) -> Option<String>;

/// The catalog path: `$LIMES_MCP_CATALOG`, else [`DEFAULT_CATALOG`].
///
/// An empty value counts as unset, because an env var set to "" is how a shell script
/// clears one, and treating it as a path named "" would produce a confusing ENOENT.
pub fn catalog_path(lookup: Lookup<'_>) -> String {
    lookup("LIMES_MCP_CATALOG")
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| DEFAULT_CATALOG.to_string())
}

/// Where a gateway lives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewayAddr {
    pub host: String,
    pub port: u16,
}

impl GatewayAddr {
    /// The `host:port` form used in messages and URLs.
    pub fn authority(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }
}

/// Resolve the gateway address.
///
/// Precedence, as documented: `LIMES_GATEWAY_PORT` (a port on loopback), then the
/// host:port of `LIMES_API_BASE` (which is what the deployment already sets), then the
/// gateway's default loopback port. The gateway shares the agent's network namespace, so
/// its address is always loopback.
pub fn gateway_addr(lookup: Lookup<'_>) -> Result<GatewayAddr, String> {
    if let Some(raw) = lookup("LIMES_GATEWAY_PORT") {
        let raw = raw.trim();
        if !raw.is_empty() {
            let port = raw
                .parse::<u16>()
                .map_err(|_| format!("LIMES_GATEWAY_PORT is not a port: {raw:?}"))?;
            if port == 0 {
                return Err("LIMES_GATEWAY_PORT is 0, which is not a port".to_string());
            }
            return Ok(GatewayAddr {
                host: "127.0.0.1".to_string(),
                port,
            });
        }
    }
    if let Some(base) = lookup("LIMES_API_BASE") {
        let base = base.trim();
        if !base.is_empty() {
            return parse_base(base);
        }
    }
    Ok(GatewayAddr {
        host: "127.0.0.1".to_string(),
        port: DEFAULT_GATEWAY_PORT,
    })
}

/// Parse `http://host:port/path` (or a bare `host:port`) into the authority.
///
/// The deployment sets `LIMES_API_BASE=http://127.0.0.1:18990/v1` for the model's own
/// client, so reusing it costs no extra configuration. A base with no port takes the
/// scheme's default; the gateway is plain HTTP, but honouring the announced scheme keeps
/// the error a connection error rather than a silent wrong port.
fn parse_base(base: &str) -> Result<GatewayAddr, String> {
    let (scheme, rest) = match base.split_once("://") {
        Some((scheme, rest)) => (scheme.to_ascii_lowercase(), rest),
        None => ("http".to_string(), base),
    };
    let authority = rest.split('/').next().unwrap_or(rest);
    let default_port = if scheme == "https" { 443 } else { 80 };
    let (host, port) = match authority.rsplit_once(':') {
        // A bracketed IPv6 authority keeps its colons inside the brackets; the gateway
        // is loopback in every supported deployment, so this is a guard, not a feature.
        Some((host, port)) if !host.ends_with(']') || authority.starts_with('[') => {
            if let Ok(port) = port.parse::<u16>() {
                (host.to_string(), port)
            } else {
                (authority.to_string(), default_port)
            }
        }
        _ => (authority.to_string(), default_port),
    };
    if host.is_empty() {
        return Err(format!(
            "LIMES_API_BASE does not name a host: {base:?} (set LIMES_GATEWAY_PORT instead)"
        ));
    }
    Ok(GatewayAddr {
        host: host.trim_start_matches('[').trim_end_matches(']').to_string(),
        port,
    })
}

/// The call timeout: `$LIMES_MCP_TIMEOUT_MS`, else [`DEFAULT_TIMEOUT_MS`].
///
/// A malformed or zero value is an error rather than a silent fallback: a timeout the
/// operator tried to set is worth reporting, and zero would mean "no timeout at all".
pub fn timeout_ms(lookup: Lookup<'_>) -> Result<u64, String> {
    match lookup("LIMES_MCP_TIMEOUT_MS") {
        Some(raw) => {
            let raw = raw.trim();
            if raw.is_empty() {
                return Ok(DEFAULT_TIMEOUT_MS);
            }
            let value = raw
                .parse::<u64>()
                .map_err(|_| format!("LIMES_MCP_TIMEOUT_MS is not a number: {raw:?}"))?;
            if value == 0 {
                return Err("LIMES_MCP_TIMEOUT_MS is 0; omit it for the 60000 ms default".to_string());
            }
            Ok(value)
        }
        None => Ok(DEFAULT_TIMEOUT_MS),
    }
}

/// The environment-variable stem for one catalog server: uppercase, every character that
/// is not `[A-Za-z0-9]` folded to `_`.
///
/// `github` -> `LIMES_MCP_GITHUB`; `my-server.v2` -> `LIMES_MCP_MY_SERVER_V2`. This is the
/// only bridge between the catalog's human names and the gateway's configuration, so the
/// two agree without a second mapping file.
pub fn env_prefix(server: &str) -> String {
    let mut out = String::with_capacity("LIMES_MCP_".len() + server.len());
    out.push_str("LIMES_MCP_");
    for c in server.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_uppercase());
        } else {
            out.push('_');
        }
    }
    out
}

/// The variable that holds a server's key: `LIMES_MCP_<SERVER>_KEY`.
pub fn key_var(server: &str) -> String {
    format!("{}_KEY", env_prefix(server))
}

/// The variable that holds a path to a file containing the key:
/// `LIMES_MCP_<SERVER>_KEY_FILE` (the gateway trims the trailing newline).
pub fn key_file_var(server: &str) -> String {
    format!("{}_KEY_FILE", env_prefix(server))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let pairs: Vec<(String, String)> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |name| {
            pairs
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.clone())
        }
    }

    #[test]
    fn env_prefix_normalizes_a_server_name() {
        assert_eq!(env_prefix("github"), "LIMES_MCP_GITHUB");
        assert_eq!(env_prefix("my-server.v2"), "LIMES_MCP_MY_SERVER_V2");
        assert_eq!(env_prefix("A b_c"), "LIMES_MCP_A_B_C");
        assert_eq!(key_var("github"), "LIMES_MCP_GITHUB_KEY");
        assert_eq!(key_file_var("github"), "LIMES_MCP_GITHUB_KEY_FILE");
    }

    #[test]
    fn gateway_address_prefers_the_explicit_port() {
        let lookup = env(&[
            ("LIMES_GATEWAY_PORT", "12345"),
            ("LIMES_API_BASE", "http://10.0.0.1:9999/v1"),
        ]);
        assert_eq!(
            gateway_addr(&lookup).unwrap(),
            GatewayAddr {
                host: "127.0.0.1".into(),
                port: 12345
            }
        );
    }

    #[test]
    fn gateway_address_falls_back_to_the_api_base_then_the_default() {
        let base = env(&[("LIMES_API_BASE", "http://127.0.0.1:18991/v1")]);
        assert_eq!(
            gateway_addr(&base).unwrap(),
            GatewayAddr {
                host: "127.0.0.1".into(),
                port: 18991
            }
        );
        let empty = env(&[]);
        assert_eq!(
            gateway_addr(&empty).unwrap(),
            GatewayAddr {
                host: "127.0.0.1".into(),
                port: DEFAULT_GATEWAY_PORT
            }
        );
        let no_port = env(&[("LIMES_API_BASE", "http://gateway.internal/v1")]);
        assert_eq!(gateway_addr(&no_port).unwrap().port, 80);
    }

    #[test]
    fn a_bad_port_is_reported_not_guessed() {
        let lookup = env(&[("LIMES_GATEWAY_PORT", "not-a-port")]);
        assert!(gateway_addr(&lookup).is_err());
        let zero = env(&[("LIMES_GATEWAY_PORT", "0")]);
        assert!(gateway_addr(&zero).is_err());
    }

    #[test]
    fn timeout_defaults_and_is_validated() {
        assert_eq!(timeout_ms(&env(&[])).unwrap(), DEFAULT_TIMEOUT_MS);
        assert_eq!(timeout_ms(&env(&[("LIMES_MCP_TIMEOUT_MS", "2500")])).unwrap(), 2500);
        assert!(timeout_ms(&env(&[("LIMES_MCP_TIMEOUT_MS", "soon")])).is_err());
        assert!(timeout_ms(&env(&[("LIMES_MCP_TIMEOUT_MS", "0")])).is_err());
    }

    #[test]
    fn catalog_path_defaults_and_ignores_empty() {
        assert_eq!(catalog_path(&env(&[])), DEFAULT_CATALOG);
        assert_eq!(catalog_path(&env(&[("LIMES_MCP_CATALOG", "")])), DEFAULT_CATALOG);
        assert_eq!(
            catalog_path(&env(&[("LIMES_MCP_CATALOG", "/tmp/catalog.json")])),
            "/tmp/catalog.json"
        );
    }
}
