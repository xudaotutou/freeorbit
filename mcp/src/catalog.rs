//! The MCP catalog: the read-only list of servers and tools this machine is allowed to use.
//!
//! Shape (mounted at `/mcp/catalog.json` by default):
//!
//! ```json
//! {"servers":[{"name":"github","url":"https://api.githubcopilot.com/mcp/",
//!              "tools":[{"name":"search_code","description":"Search code"}]}]}
//! ```
//!
//! The catalog is *discovery*, not configuration: it names what exists so the model can
//! read it and the CLI can refuse an unknown name before touching the gateway. The gateway
//! holds the real URL and the credential, keyed by the same server name.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::fs;

/// The whole catalog document.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct Catalog {
    #[serde(default)]
    pub servers: Vec<Server>,
}

/// One MCP server the machine may call.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct Server {
    pub name: String,
    /// Informational only: the gateway owns the URL it actually forwards to.
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub tools: Vec<Tool>,
}

/// One tool a server exposes.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct Tool {
    pub name: String,
    #[serde(default)]
    pub description: String,
}

impl Catalog {
    /// The server with this exact name.
    pub fn server(&self, name: &str) -> Option<&Server> {
        self.servers.iter().find(|server| server.name == name)
    }

    /// Check a `server tool` pair against the catalog, with an error that lists what was
    /// actually available so a model can correct itself in one turn.
    pub fn validate(&self, server: &str, tool: &str) -> Result<(), String> {
        let found = match self.server(server) {
            Some(found) => found,
            None => {
                let names = self.names();
                return Err(format!(
                    "no MCP server named {server:?} in the catalog (available: {names})"
                ));
            }
        };
        if found.tools.iter().any(|entry| entry.name == tool) {
            return Ok(());
        }
        let tools = if found.tools.is_empty() {
            "none".to_string()
        } else {
            found
                .tools
                .iter()
                .map(|entry| entry.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        };
        Err(format!(
            "MCP server {server:?} has no tool {tool:?} in the catalog (available: {tools})"
        ))
    }

    fn names(&self) -> String {
        if self.servers.is_empty() {
            "none".to_string()
        } else {
            self.servers
                .iter()
                .map(|server| server.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        }
    }
}

/// A catalog failure, carried together with the path so every caller can print one clear
/// sentence that says which file to fix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogError {
    path: String,
    detail: String,
}

impl CatalogError {
    fn new(path: &str, detail: impl Into<String>) -> Self {
        CatalogError {
            path: path.to_string(),
            detail: detail.into(),
        }
    }
}

impl fmt::Display for CatalogError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.detail, self.path)
    }
}

impl std::error::Error for CatalogError {}

/// Read and parse the catalog at `path`.
pub fn load(path: &str) -> Result<Catalog, CatalogError> {
    let text = fs::read_to_string(path).map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => CatalogError::new(
            path,
            "catalog not found (set LIMES_MCP_CATALOG or mount the catalog read-only)",
        ),
        std::io::ErrorKind::PermissionDenied => {
            CatalogError::new(path, "catalog is not readable (expected a read-only mount)")
        }
        _ => CatalogError::new(path, format!("cannot read the catalog: {error}")),
    })?;
    parse(path, &text)
}

/// Parse catalog JSON. Public so the tests, and a future `--catalog` flag, do not need a
/// file to exercise the shape rules.
pub fn parse(path: &str, text: &str) -> Result<Catalog, CatalogError> {
    let catalog: Catalog = serde_json::from_str(text)
        .map_err(|error| CatalogError::new(path, format!("the catalog is not valid JSON: {error}")))?;
    for server in &catalog.servers {
        if server.name.trim().is_empty() {
            return Err(CatalogError::new(
                path,
                "the catalog has a server with an empty name",
            ));
        }
    }
    Ok(catalog)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DOC: &str = r#"{
      "servers": [
        {"name": "github", "url": "https://api.githubcopilot.com/mcp/",
         "tools": [
           {"name": "search_code", "description": "Search code across repositories"},
           {"name": "get_file", "description": "Read one file"}
         ]},
        {"name": "docs", "url": "https://docs.example/mcp", "tools": []}
      ]
    }"#;

    #[test]
    fn parses_the_documented_shape() {
        let catalog = parse("/mcp/catalog.json", DOC).unwrap();
        assert_eq!(catalog.servers.len(), 2);
        let github = catalog.server("github").unwrap();
        assert_eq!(github.url, "https://api.githubcopilot.com/mcp/");
        assert_eq!(github.tools[0].name, "search_code");
        assert_eq!(github.tools[0].description, "Search code across repositories");
        assert!(catalog.server("missing").is_none());
    }

    #[test]
    fn validates_a_server_and_a_tool() {
        let catalog = parse("catalog.json", DOC).unwrap();
        assert!(catalog.validate("github", "search_code").is_ok());
        let no_server = catalog.validate("gitlab", "search_code").unwrap_err();
        assert!(no_server.contains("no MCP server named \"gitlab\""), "{no_server}");
        assert!(no_server.contains("available: github, docs"), "{no_server}");
        let no_tool = catalog.validate("github", "delete_repo").unwrap_err();
        assert!(no_tool.contains("has no tool \"delete_repo\""), "{no_tool}");
        assert!(no_tool.contains("search_code, get_file"), "{no_tool}");
    }

    #[test]
    fn a_broken_catalog_names_its_path() {
        let error = parse("/mcp/catalog.json", "{not json").unwrap_err();
        assert!(error.to_string().contains("/mcp/catalog.json"), "{error}");
        assert!(error.to_string().contains("not valid JSON"), "{error}");
    }

    #[test]
    fn a_missing_catalog_is_a_clear_error_not_a_panic() {
        let error = load("/nonexistent/limes-mcp-test/catalog.json").unwrap_err();
        assert!(error.to_string().contains("catalog not found"), "{error}");
        assert!(
            error.to_string().contains("LIMES_MCP_CATALOG"),
            "the error should name the variable to fix: {error}"
        );
    }

    #[test]
    fn an_empty_server_name_is_refused() {
        let error = parse("catalog.json", r#"{"servers":[{"name":"  "}]}"#).unwrap_err();
        assert!(error.to_string().contains("empty name"), "{error}");
    }

    #[test]
    fn an_empty_catalog_is_valid_and_says_none() {
        let catalog = parse("catalog.json", r#"{"servers": []}"#).unwrap();
        assert!(catalog.servers.is_empty());
        let error = catalog.validate("github", "search_code").unwrap_err();
        assert!(error.contains("available: none"), "{error}");
    }
}
