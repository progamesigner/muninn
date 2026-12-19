# Connect an MCP client

Every MCP client connects over one of the two transports:

- **stdio sidecar** — the client *launches* `muninn` itself, so it owns the process lifecycle. You supply `MUNINN_ROOT_DIR` and `MUNINN_TRANSPORT=stdio` through the client's env block. The binary must be on `PATH` (or give an absolute path).
- **Local HTTP** — you run `muninn` yourself (HTTP is the default transport, on `127.0.0.1:8000`) and point the client at `http://127.0.0.1:8000/mcp`. Start the server *before* the client connects.
- **Docker sidecar** — a stdio sidecar that needs no local `muninn` binary: the client launches `docker run -i ... ghcr.io/progamesigner/muninn:latest`, which speaks stdio over the container's stdin/stdout. The image already sets `MUNINN_ROOT_DIR=/vault`, so mount your vault there.

The snippets below show all three per client. When `MUNINN_HTTP_BEARER` is set, attach `Authorization: Bearer <token>` through whatever header mechanism the client exposes (noted inline where relevant).

### Claude Desktop

`claude_desktop_config.json` (stdio only):

```json
{
  "mcpServers": {
    "muninn": {
      "command": "muninn",
      "env": {
        "MUNINN_ROOT_DIR": "/Users/me/vault",
        "MUNINN_LOCK_DIR": "/Users/me/muninn-locks",
        "MUNINN_TRANSPORT": "stdio"
      }
    },
    "muninn-docker": {
      "command": "docker",
      "args": [
        "run", "-i", "--rm",
        "-e", "MUNINN_TRANSPORT=stdio",
        "-v", "/Users/me/vault:/vault",
        "ghcr.io/progamesigner/muninn:latest"
      ]
    }
  }
}
```

### Claude Code

Add it from the CLI — stdio (note the `--` before the server command):

```sh
claude mcp add muninn \
  --env MUNINN_ROOT_DIR=/path/to/vault --env MUNINN_LOCK_DIR=/path/to/muninn-locks \
  --env MUNINN_TRANSPORT=stdio \
  -- muninn

# …or HTTP against an already-running server:
claude mcp add --transport http muninn http://127.0.0.1:8000/mcp
```

Or commit a project-scoped `.mcp.json` (`mcpServers` key; `command`/`env` for stdio, `type`/`url` for HTTP):

```json
{
  "mcpServers": {
    "muninn-stdio": {
      "command": "muninn",
      "env": { "MUNINN_ROOT_DIR": "/path/to/vault", "MUNINN_LOCK_DIR": "/path/to/muninn-locks", "MUNINN_TRANSPORT": "stdio" }
    },
    "muninn-http": {
      "type": "http",
      "url": "http://127.0.0.1:8000/mcp"
    },
    "muninn-docker": {
      "command": "docker",
      "args": [
        "run", "-i", "--rm",
        "-e", "MUNINN_TRANSPORT=stdio",
        "-v", "/path/to/vault:/vault",
        "ghcr.io/progamesigner/muninn:latest"
      ]
    }
  }
}
```

### Codex CLI

`~/.codex/config.toml` — each server is a `[mcp_servers.<name>]` table. A `command` key makes it a stdio server; a `url` key (no `command`) makes it streamable HTTP:

```toml
# stdio sidecar
[mcp_servers.muninn]
command = "muninn"
env = { MUNINN_ROOT_DIR = "/path/to/vault", MUNINN_LOCK_DIR = "/path/to/muninn-locks", MUNINN_TRANSPORT = "stdio" }

# …or HTTP against an already-running server (use one table or the other)
[mcp_servers.muninn]
url = "http://127.0.0.1:8000/mcp"
# bearer_token_env_var = "MUNINN_TOKEN"   # if MUNINN_HTTP_BEARER is set

# …or a Docker stdio sidecar (no local binary needed)
[mcp_servers.muninn-docker]
command = "docker"
args = ["run", "-i", "--rm", "-e", "MUNINN_TRANSPORT=stdio", "-v", "/path/to/vault:/vault", "ghcr.io/progamesigner/muninn:latest"]
```

`codex mcp add muninn -- muninn` is the stdio shortcut; HTTP servers are added by editing `config.toml`.

### Antigravity CLI

Edit the MCP config at `~/.gemini/antigravity/mcp_config.json` (in the IDE: Agent panel → **MCP Servers** → **Manage MCP Servers** → **View raw config**). The top-level key is `mcpServers`, and HTTP uses **`serverUrl`** — *not* `url`:

```json
{
  "mcpServers": {
    "muninn-stdio": {
      "command": "muninn",
      "env": { "MUNINN_ROOT_DIR": "/path/to/vault", "MUNINN_LOCK_DIR": "/path/to/muninn-locks", "MUNINN_TRANSPORT": "stdio" }
    },
    "muninn-http": {
      "serverUrl": "http://127.0.0.1:8000/mcp"
    },
    "muninn-docker": {
      "command": "docker",
      "args": [
        "run", "-i", "--rm",
        "-e", "MUNINN_TRANSPORT=stdio",
        "-v", "/path/to/vault:/vault",
        "ghcr.io/progamesigner/muninn:latest"
      ]
    }
  }
}
```

### GitHub Copilot

Workspace `.vscode/mcp.json` — Copilot (agent mode) reads VS Code's MCP config. The top-level key is **`servers`** (not `mcpServers`) and every entry carries an explicit `type`. Optional `inputs` prompt for secrets:

```json
{
  "inputs": [
    { "type": "promptString", "id": "muninn-token", "description": "Muninn bearer", "password": true }
  ],
  "servers": {
    "muninn-stdio": {
      "type": "stdio",
      "command": "muninn",
      "env": { "MUNINN_ROOT_DIR": "${workspaceFolder}/vault", "MUNINN_LOCK_DIR": "${workspaceFolder}/muninn-locks", "MUNINN_TRANSPORT": "stdio" }
    },
    "muninn-http": {
      "type": "http",
      "url": "http://127.0.0.1:8000/mcp",
      "headers": { "Authorization": "Bearer ${input:muninn-token}" }
    },
    "muninn-docker": {
      "type": "stdio",
      "command": "docker",
      "args": [
        "run", "-i", "--rm",
        "-e", "MUNINN_TRANSPORT=stdio",
        "-v", "${workspaceFolder}/vault:/vault",
        "ghcr.io/progamesigner/muninn:latest"
      ]
    }
  }
}
```

Drop the `inputs` block and the `headers` line when no bearer is configured.

### VS Code

VS Code's native MCP support uses the **same `.vscode/mcp.json` format** shown for Copilot above (the `servers` key, `type: stdio` / `type: http`). The only difference is *where* it can live: per workspace in `.vscode/mcp.json`, or for all workspaces in your user profile — open the latter via the command palette (**MCP: Open User Configuration**) rather than editing it by hand.

### OpenCode

`opencode.json` — servers live under the `mcp` key. OpenCode names the transports `local`/`remote`, takes `command` as an **array**, and uses `environment` (not `env`):

```json
{
  "$schema": "https://opencode.ai/config.json",
  "mcp": {
    "muninn-local": {
      "type": "local",
      "command": ["muninn"],
      "enabled": true,
      "environment": { "MUNINN_ROOT_DIR": "/path/to/vault", "MUNINN_LOCK_DIR": "/path/to/muninn-locks", "MUNINN_TRANSPORT": "stdio" }
    },
    "muninn-remote": {
      "type": "remote",
      "url": "http://127.0.0.1:8000/mcp",
      "enabled": true
    },
    "muninn-docker": {
      "type": "local",
      "command": ["docker", "run", "-i", "--rm", "-e", "MUNINN_TRANSPORT=stdio", "-v", "/path/to/vault:/vault", "ghcr.io/progamesigner/muninn:latest"],
      "enabled": true
    }
  }
}
```

For a bearer-protected remote, add `"headers": { "Authorization": "Bearer …" }`.

### Generic MCP client

Most clients accept the canonical `mcpServers` block — `command`/`env` for a stdio sidecar, `url` for Local HTTP:

```json
{
  "mcpServers": {
    "muninn-stdio": {
      "command": "muninn",
      "env": { "MUNINN_ROOT_DIR": "/path/to/vault", "MUNINN_LOCK_DIR": "/path/to/muninn-locks", "MUNINN_TRANSPORT": "stdio" }
    },
    "muninn-http": {
      "url": "http://127.0.0.1:8000/mcp"
    },
    "muninn-docker": {
      "command": "docker",
      "args": [
        "run", "-i", "--rm",
        "-e", "MUNINN_TRANSPORT=stdio",
        "-v", "/path/to/vault:/vault",
        "ghcr.io/progamesigner/muninn:latest"
      ]
    }
  }
}
```

### curl (raw HTTP transport)

For poking the HTTP transport directly, without an MCP client:

```sh
# Liveness and readiness probes.
curl http://127.0.0.1:8000/healthz
curl http://127.0.0.1:8000/readyz

# An MCP request (Streamable HTTP requires the dual Accept header).
curl -X POST http://127.0.0.1:8000/mcp \
  -H 'Accept: application/json, text/event-stream' \
  -H 'Content-Type: application/json' \
  -d '{"jsonrpc":"2.0","id":1,"method":"tools/list"}'
```

When `MUNINN_HTTP_BEARER` is set, add `-H "Authorization: Bearer <token>"`.
