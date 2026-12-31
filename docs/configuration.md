# Configuration

Only `MUNINN_ROOT_DIR` is required. A command-line flag overrides the matching
environment variable. To inspect the effective settings without starting a server,
run `muninn --root-dir /path/to/vault --print-config` with an existing directory.

## Vault and writers

| Variable | Default | Description |
|---|---|---|
| `MUNINN_ROOT_DIR` | *(required)* | Absolute path to the vault root. Must exist, be a directory, and be canonicalisable. |
| `MUNINN_LOCK_DIR` | [Platform default](deployment.md#write-locks-and-upgrades) | Absolute directory shared by every writer of the same vault. Must be separate from both the vault and recall index, including ancestor paths and symlink aliases. Invalid overrides fail startup. |
| `MUNINN_LOCK_STRIPES` | `256` | Integer from 1 to 65536, including non-powers of two. All writers must agree; an existing layout with different rules fails startup. |
| `MUNINN_AGENTS_DIR` | `Agents` | Relative path to the folder containing all channels. The vault root is invalid. |
| `MUNINN_CHANNELS_FILE` | *(unset)* | JSON file declaring [shared channels](configuration.md#channels) and their access rules. Read once at startup. Unset leaves only private channels. |
| `MUNINN_VFS_SCHEME` | `<agent>.<user>` | Each placeholder becomes a required scope parameter on every tool call. At least one placeholder is required. |

## Session files

| Variable | Default | Description |
|---|---|---|
| `MUNINN_SESSION_CONTEXT_TEMPLATE_FILE` | `<root>/AGENT_SESSION_CONTEXT.md` | Path to the global full session-context template (see [Session context](session-context.md#session-context)). Relative paths resolve against the vault root. Need not exist — falls back to the compiled-in default. |
| `MUNINN_SESSION_BOOTSTRAP_TEMPLATE_FILE` | `<root>/AGENT_SESSION_BOOTSTRAP.md` | Path to the global lean session-bootstrap template (see [Session context](session-context.md#session-context)). Relative paths resolve against the vault root. Need not exist — falls back to the compiled-in default. |
| `MUNINN_MEMORY_LAYOUT_TEMPLATE_FILE` | `<root>/AGENT_MEMORY_LAYOUT.md` | Path to the global memory-layout template (see [Session context](session-context.md#session-context)). Relative paths resolve against the vault root. Need not exist — falls back to the compiled-in default. |
| `MUNINN_MEMORY_CONVENTIONS_FILE` | `<root>/AGENT_MEMORY_CONVENTIONS.md` | Path to the global memory-conventions file, appended after the layout (see [Session context](session-context.md#session-context)). Relative paths resolve against the vault root. Need not exist — nothing is appended. |

## Access policy

| Variable | Default | Description |
|---|---|---|
| `MUNINN_POLICY` | `namespaced` | One of `scoped`, `namespaced`, `readonly`, `readwrite` (see [Policies](configuration.md#policies)). |

## Transport and authentication

| Variable | Default | Description |
|---|---|---|
| `MUNINN_TRANSPORT` | `http` | `http` or `stdio`. |
| `MUNINN_HTTP_BIND` | `127.0.0.1:8000` | HTTP bind address (http transport only). |
| `MUNINN_HTTP_BEARER` | *(unset)* | If set, `POST/GET /mcp` requires `Authorization: Bearer <token>`. The static bearer carries the all-scopes grant. When both this and `MUNINN_HTTP_TOKENS_FILE` are unset → unauthenticated (a startup `WARN` is logged). |
| `MUNINN_HTTP_TOKENS_FILE` | *(unset)* | Path to a JSON file mapping bearer tokens to per-scope grants: `{ "tokens": [ { "token": "…", "scopes": { "agent": "jarvis", "user": "*" } } ] }`. Grant keys must be the active scheme's placeholders; values are exact strings or `*`; duplicate tokens union their grants. Requests presenting a scoped token may only name scopes its grant covers (`scope_denied` / HTTP `403` on `/v1/context` otherwise); unknown bearers get `401`. Read once at startup (rotation requires a restart); invalid files fail startup; token values never appear in logs or `--print-config`. Ignored under the `stdio` transport. |
| `MUNINN_HTTP_ALLOWED_HOSTS` | *(unset)* | Comma-separated `Host` allow-list for the http transport's DNS-rebinding protection. Unset → loopback only (`localhost`, `127.0.0.1`, `::1`). List the cluster/ingress hostnames clients use (e.g. `muninn.default.svc.cluster.local,muninn.example.com:8000`); a bare hostname matches any port. The single value `*` disables `Host` validation (logs a `WARN`) — only for deployments that terminate `Host` trust at an upstream proxy. |

## Dates, visibility and logging

| Variable | Default | Description |
|---|---|---|
| `MUNINN_TIMEZONE` | `UTC` | IANA timezone used to date diary entries. |
| `MUNINN_HONOR_IGNORE_FILES` | `true` | Honour `.ignore` / `.gitignore` / `.obsidianignore` (nested, composed per-directory like `git`; `.obsidianignore` overrides `.ignore`, which overrides `.gitignore`) for list and direct addressing. Strict boolean (`true`/`false`). |
| `MUNINN_INCLUDE_HIDDEN` | `false` | Include dotfiles/dot-directories. Strict boolean. |
| `MUNINN_INCLUDE_HIDDEN_GLOBS` | *(empty)* | Comma-separated gitignore-style globs (relative to the vault root) whose matches — and their whole subtree — are exempt from hidden filtering while other dotfiles stay excluded. E.g. `.obsidian/**,**/.config`. Ignore-file rules still apply unless also disabled. |
| `MUNINN_PRUNE_EMPTY_DIRS` | `true` | Remove the parent folders that `delete_memory_note` and `rename_memory_note` leave empty, up to the vault root, agents folder, or per-scope root. Folders that still hold anything, including hidden or ignored files, are kept. Strict boolean. |
| `MUNINN_LOG` | `warn,muninn=info` | `tracing` env-filter directive. Logs always go to stderr. |

## Search

| Variable | Default | Description |
|---|---|---|
| `MUNINN_RECALL_BACKEND` | `simple` | Content-recall backend: `simple` (case-insensitive substring + regex), `tantivy` (BM25 ranking + frontmatter property filters; requires the `recall-tantivy` build feature, else falls back to `simple`), or `off` (no `recall_memory_notes` tool). |
| `MUNINN_RECALL_WATCH_DEBOUNCE_MS` | `500` | Filesystem-watcher debounce window for external edits. |
| `MUNINN_RECALL_REGEX_SCAN_BYTES` | `67108864` | Byte cap on a regex-only recall scan before it truncates (the result is flagged). |
| `MUNINN_RECALL_MAX_RESIDENT_SCOPES` | `256` | Cap on resident per-scope indexes before idle ones are evicted (they rebuild on next use). |
| `MUNINN_RECALL_FRESHNESS_MS` | `2000` | How long an index stays fresh before a query re-runs the stat-diff reconcile (the watcher can mark it dirty sooner). |
| `MUNINN_RECALL_INDEX_DIR` | *(unset)* | Directory for persistent on-disk recall indexes, so a restart re-reads only what changed while the server was down instead of rebuilding from the whole vault (see [Persistent recall index](search.md#persistent-recall-index)). Unset — the default — keeps every index in memory and writes no index data to disk. Must be an absolute path **outside** the vault root (a path inside it fails startup: the vault watcher would see every index write). `tantivy` backend only; under `simple` it is ignored with a startup `WARN`. One writer per directory. |

## VFS scheme

With the default scheme and scope `{agent: "jarvis", user: "tony.work"}`, the caller sees the following paths. The first folder under `Agents/` selects the channel, so tools need no separate channel argument.

| MCP path | File in the vault |
|---|---|
| `Agents/@/PERSONA.md` | `Agents/@jarvis.tony~2ework/PERSONA.01abcd2345ef6789.md` |
| `Agents/@/topics/plan.md` | `Agents/@jarvis.tony~2ework/topics/plan.1234567890abcdef.md` |
| `Agents/team/plan.md` | `Agents/team/plan.234567890abcdefg.md` |
| `Actions/plan.md` | `Actions/plan.md` |

Pass raw scope values to MCP. Muninn encodes each component separately before joining them with dots. Lowercase ASCII letters, digits, `_` and `-` stay unchanged. Each other UTF-8 byte becomes `~` and two lowercase hex digits. A dot becomes `~2e`, a literal tilde becomes `~7e`, and uppercase letters remain distinct on case-insensitive disks. Values containing slashes, backslashes or NUL and the values `.` and `..` are invalid.

## Policies

The server policy controls private channels and notes outside the managed folder.

| Policy | Private channel | Outside agents folder |
|---|---|---|
| `scoped` | own-scope read/write | **denied** |
| `namespaced` *(default)* | own-scope read/write | read-only |
| `readonly` | own-scope read-only | read-only |
| `readwrite` | own-scope read/write | read/write |

Anything resolving outside the vault root is always denied.

Shared [channels](configuration.md#channels) use their own ACLs. The `readonly` policy disables writes everywhere. The other policies leave shared channel access to the ACL.

## Channels

Every scope has a private channel with exactly one member. The virtual name `@` always selects the caller's channel. Names starting with `@` are reserved. Declare shared channels as direct children of the managed folder in `MUNINN_CHANNELS_FILE`.

```json
{
  "channels": [
    {
      "path": "Agents/team",
      "read":  [{ "agent": "jarvis", "user": "tony" }, { "agent": "friday", "user": "*" }],
      "write": [{ "agent": "jarvis", "user": "tony" }]
    }
  ]
}
```

- **ACL entries name every scope placeholder.** Each value is an exact string or `*`. The ACL is matched against the caller's scope parameters, not the HTTP token, so it works the same under `stdio` and with any bearer that may act as that scope.
- **Write needs read.** A scope listed only under `write` gets no access.
- **Readers share a path.** Every member sees the same note at `Agents/team/plan.md`.
- **Unconfigured folders are denied.** A path under the channels folder that no channel covers is hidden from listings and answers `path_not_permitted`. A folder created before its ACL is written is never exposed.
- **Errors do not reveal channels.** A scope that cannot read a channel gets `path_not_permitted` for any path in it, the same as for a missing path. A scope that can read but not write gets `write_denied`.
- **Search is isolated.** Each channel has its own recall index. Use `path_prefix` to narrow a query to `Agents/team`.
- **Backlinks follow the reader.** A reader of a channel note sees backlinks from the same channel, from the shared region, and from its own scoped notes, never from another scope's notes.
- **Session files stay private.** Core files, the diary and the heartbeat stay inside the agents folder. The default layout lists the channels the scope can read, so an agent learns where it may share notes.
- **Renames repair every visible link.** Renaming a note rewrites links to it in every channel you can read, so it needs write access to each of those channels; otherwise it fails with `write_denied` and nothing changes.
- **Channel folders stay.** Deleting or moving the last note of a channel removes empty subfolders but keeps the channel folder itself.

Use a direct child of the managed folder such as `Agents/team`. Names starting
with `@` are reserved for private channels. Hidden segments, nested channels and
duplicate names (including case variants) are invalid. Restart after changing
the ACL. Test with one writer, one reader and one scope without access.

See the [trust model](security.md) before accepting requests from other users.
