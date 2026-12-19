# Session context

Use `/v1/bootstrap` for a short startup message, `/v1/context` for the
[foundational files](tools.md#private-channel-root) and `/v1/layout` for
paths, channels and conventions. A new vault works with the built-in defaults.
To add local guidance, create `AGENT_MEMORY_CONVENTIONS.md` in the vault root.

## Customize the templates

Each template is a Markdown file. Muninn substitutes these placeholders
when a client requests the document.

- `{{files.persona}}`, `{{files.prompt}}`, `{{files.rules}}`, `{{files.user}}`, `{{files.memory}}` — the foundational file contents (a missing file renders a sentinel)
- `{{scope.<key>}}` — a scope value (e.g. `{{scope.agent}}`); `<key>` is any scheme placeholder
- `{{agents_dir}}` and `{{agents_prefix}}` — the private channel path (`Agents/@`) and its slash-terminated prefix
- `{{channels}}` (layout only) — a `## Channels` section listing the [channels](configuration.md#channels) the scope can read, each marked read/write or read-only; empty when there are none
- `{{scope_directive}}` — the server-generated banner naming the active scope keys
- `{{onboarding_directive}}` — empty unless foundational files are missing, then a directive to interview the user and commit them via `write_memory_notes`

The renderer produces two kinds, each with its own template family:

- **Full context** (`AGENT_SESSION_CONTEXT.md`): orders the sections `PERSONA → RULES → MEMORY → USER → PROMPT`, then the onboarding directive and a pointer to the layout. For the model to pull its full operating context.
- **Lean bootstrap** (`AGENT_SESSION_BOOTSTRAP.md`): scope banner + `RULES` + onboarding directive + pointers to the full context and the layout — small enough to fit a SessionStart byte budget.

The **layout** (vault structure, the core-files-vs-filesystem distinction, the path-addressing rule, and the documented line caps) lives in its own `AGENT_MEMORY_LAYOUT.md`, served on demand rather than embedded in every render. External-tool facts (camera, SSH, etc.) belong in `PROMPT.md`. Operators who supply their own templates fully control that prose.

A vault that only wants to add its own rules puts them in `AGENT_MEMORY_CONVENTIONS.md` instead. It is resolved the same way (per-scope, then `MUNINN_MEMORY_CONVENTIONS_FILE`, with no compiled-in default) and appended after whichever layout won, so the vault keeps the server's default layout as it changes. A blank conventions file adds nothing.

Each template is resolved per request, first hit wins (the bootstrap and layout follow the same layering with their own filenames and env vars):

1. a file in the caller's private channel
2. the global file at `MUNINN_SESSION_CONTEXT_TEMPLATE_FILE` / `MUNINN_SESSION_BOOTSTRAP_TEMPLATE_FILE` / `MUNINN_MEMORY_LAYOUT_TEMPLATE_FILE`
3. a compiled-in default

Unknown `{{…}}` tokens stay in the output. Missing files appear in the
`missing` array so the client can ask the user what to add.

## Choose an interface

| Surface | Shape | For |
|---|---|---|
| `load_session_context` tool | `{ rendered, missing }` (full context) | the model pulling its own context mid-session |
| `session-context` resource | `muninn://session-context/{…}` (full context) | client auto-attach |
| `session-bootstrap` resource | `muninn://session-bootstrap/{…}` (lean) | session-start injection |
| `session-layout` resource | `muninn://session-layout/{…}` (layout) | on-demand vault mechanics |
| `session-context` prompt | required args follow the scheme | user slash-command |
| `GET /v1/context` | `text/markdown` (or `{ rendered, missing }` JSON) | full context without MCP |
| `GET /v1/bootstrap` | `text/markdown` (or JSON) | lean session-start hook without MCP |
| `GET /v1/layout` | `text/markdown` (or JSON) | layout without MCP |

## `GET /v1/context`, `/v1/bootstrap`, `/v1/layout`

Versioned, stateless, read-only HTTP routes (HTTP transport only). `/v1/context` renders the full context, `/v1/bootstrap` the lean bootstrap (the recommended SessionStart hook target), and `/v1/layout` the vault-mechanics guidance. Each VFS-scheme placeholder is a query parameter; the scope is bound in scheme order:

```sh
# Lean bootstrap — markdown by default, drop straight into a system prompt.
curl 'http://127.0.0.1:8000/v1/bootstrap?agent=jarvis&user=tony'

# Full context as JSON ({ rendered, missing }) via content negotiation.
curl -H 'Accept: application/json' \
  'http://127.0.0.1:8000/v1/context?agent=jarvis&user=tony'

# Vault layout and conventions.
curl 'http://127.0.0.1:8000/v1/layout?agent=jarvis&user=tony'
```

All three share one behavior: missing, empty, or unexpected scope parameters return `400` with a `{ "error": … }` body; absent foundational files are never errors. They sit behind the same authentication gate as `/mcp` (add `-H "Authorization: Bearer <token>"` when `MUNINN_HTTP_BEARER` or `MUNINN_HTTP_TOKENS_FILE` is configured); a scoped token requesting a scope outside its grant gets `403`. Only the `/healthz` and `/readyz` probes are always reachable.

To bootstrap this context automatically at the start of every session — via a Claude Code / Codex `SessionStart` hook, an opencode plugin, or the MCP fallback for other clients — see [`docs/session-context-hooks.md`](session-context-hooks.md).
