# The MCP catalog, mounted read-only into the agent

`catalog.json` is the list of external tools this machine may use. It is **discovery
data**, not configuration: it names each server and its tools so the model can read them
and `limes-mcp list` can answer. The URL and the credential for each server live in the
gateway's environment (`LIMES_MCP_<SERVER>_URL`, `LIMES_MCP_<SERVER>_KEY` or
`LIMES_MCP_<SERVER>_KEY_FILE`), keyed by the same server name.

Shape:

```json
{
  "servers": [
    {
      "name": "github",
      "url": "https://api.githubcopilot.com/mcp/",
      "tools": [
        {"name": "search_code", "description": "Search code across repositories"}
      ]
    }
  ]
}
```

`url` is informational for the model; the gateway forwards to the URL in its own
environment, so the two should agree but only the gateway's copy is used.

The file ships empty on purpose: an empty catalog means the run simply has no external
tools, and `limes-mcp list` says so. Put real servers here (or point `MCP_CATALOG_DIR` at
a directory containing `catalog.json`) before starting a session.

Deployment notes:

* **compose** mounts `${MCP_CATALOG_DIR:-./deploy/mcp}` at `/mcp:ro` and sets
  `LIMES_MCP_CATALOG=/mcp/catalog.json`. The gateway's credential examples are commented
  out in `deploy/compose.yaml`; prefer `LIMES_MCP_<SERVER>_KEY_FILE` and mount
  `${MCP_SECRETS_DIR:-./deploy/mcp-secrets}` at `/mcp-secrets:ro`. That directory exists
  (with a `.gitignore`) because bind-mounting a missing host path lets the runtime create
  it as root; put one secret file per server in it and commit nothing.
* **kubernetes** mounts an `emptyDir` named `mcp`; replace it with a ConfigMap or PVC that
  contains `catalog.json`. The gateway reads its credentials from a Secret, as it already
  does for the provider key.
* **the image** must contain the `limes-mcp` binary (`make mcp-musl`) copied to a directory
  on the model's `PATH`. That copy belongs to `container/`; until it is added, mount the
  static binary into the agent container with a read-only volume instead. The command is
  not needed in the gateway container — the gateway never calls tools, it forwards.
