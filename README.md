# Muninn

Muninn is a memory server for people who run AI agents. It gives Claude, Codex
and other MCP clients a place to keep notes between sessions. The notes are
Markdown files in a directory you choose (the *vault*), so you can open the
same directory in Obsidian or a text editor and read or correct what your
agents remember.

Each request names a scope, by default an agent and a user. For example,
`Agents/@/topics/plan.md` opens a different private plan for each pair.
To work on one plan together, configure a [shared channel](docs/configuration.md#channels).

## Install

Download a [release binary](https://github.com/progamesigner/muninn/releases/latest)
for your platform. Rename it to `muninn` (`muninn.exe` on Windows) and put it on
your PATH. On Linux and macOS, run `chmod +x muninn` first. From a checkout with Rust 1.95 or newer, run
`cargo install --locked --path .`. You can also [run the container](docs/deployment.md).

**Upgrading a v1.7 vault?** [Migrate the files and permissions](docs/deployment.md#upgrading-from-v170)
before starting the new server. Old channel files can become readable by other users.

## Save your first note

Use a fresh directory on a trusted machine. These commands use a POSIX shell
and curl. By default anyone who can reach the local server can claim any scope.
Read the [security guide](docs/security.md) before sharing it.

In one terminal, create an empty vault and leave the server running.

```sh
vault=$(mktemp -d)
echo "$vault"
MUNINN_ROOT_DIR="$vault" muninn
```

In another terminal, check that the server is ready. Then create a private
note and read it back through MCP.

```sh
curl -fsS http://127.0.0.1:8000/readyz

call_muninn() {
  curl -fsS http://127.0.0.1:8000/mcp \
    -H 'Accept: application/json, text/event-stream' \
    -H 'Content-Type: application/json' -d "$1"
}

call_muninn '{
  "jsonrpc":"2.0", "id":1, "method":"tools/call",
  "params":{"name":"write_memory_note","arguments":{
    "agent":"demo","user":"alex","path":"Agents/@/topics/plan.md",
    "content":"Meet on Friday.","append":false,
    "expected_absent":true,"expected_version":null
  }}
}'

call_muninn '{
  "jsonrpc":"2.0", "id":2, "method":"tools/call",
  "params":{"name":"read_memory_note","arguments":{
    "agent":"demo","user":"alex","path":"Agents/@/topics/plan.md",
    "offset":null,"limit":null,"backlinks":false,"include_version":false
  }}
}'
```

Look for `Meet on Friday.` in the second response. Open the directory printed
in the first terminal and look under `Agents/@demo.alex/topics/`. The file
has a generated ID before `.md`. Keep it when moving files in your editor.
Use the shorter path shown above in MCP. Repeating the create call returns
`conflict` because `expected_absent` protects the existing note.

## Connect your client

Leave the server running and point a Streamable HTTP client at
`http://127.0.0.1:8000/mcp`. In Claude Code, for example:

```sh
claude mcp add --transport http muninn http://127.0.0.1:8000/mcp
```

Ask the client to read the plan with `agent=demo` and `user=alex`. The
[client examples](docs/clients.md) cover Claude Desktop, Codex, Copilot,
OpenCode and others. They also show how a client can launch Muninn itself
over stdio, so you do not have to keep a server running.

When you are done, stop the server with Ctrl+C. For everyday use, set
`MUNINN_ROOT_DIR` to a permanent directory.

## Documentation

| I want to… | Start here |
|---|---|
| Connect Claude, Codex, Copilot, OpenCode or another client | [Client examples](docs/clients.md) |
| Find, edit, link or rename notes | [Tools and note paths](docs/tools.md) |
| Search text or properties and reuse an index | [Search](docs/search.md) |
| Choose what an agent sees at startup | [Session context and HTTP endpoints](docs/session-context.md) |
| Load rules automatically | [Session start hooks](docs/session-context-hooks.md) |
| Set paths, scope keys, policies and channel access | [Configuration](docs/configuration.md) |
| Restrict which users a client can act as | [Security and trust](docs/security.md) |
| Deploy, share locks or migrate a vault | [Deployment and upgrades](docs/deployment.md) |
| Scale API and Search independently of Vault | [Distributed roles](docs/distributed.md) |
| Trace a request or change the implementation | [Architecture, trade-offs and tests](docs/architecture.md) |

For agents, call `tools/list` to discover the active scope keys and argument
schemas. Use the scope supplied by the client. Call `load_session_context`
with `include_layout: true` for vault conventions and readable channels.
Reuse the virtual paths from `list_memory_notes`.

## Development

From a checkout, run the checks before you send a change:

```sh
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test
```

CI repeats clippy and the tests with `--all-features`. The
[architecture guide](docs/architecture.md#trace-a-change) lists every check
and says which test covers which behavior.

## License

The source code and documentation for Muninn are licensed under the [Apache License 2.0](LICENSE). Third-party licenses are in `/licenses` in each container image and in the `muninn_<tag>_licenses.tar.gz` release asset.

Copyright (c) 2026 Yang Sheng Han
