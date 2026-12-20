# Muninn

An MCP server fronting a plain-markdown vault for durable, multi-tenant agent memory. One server process serves many agents concurrently; each tool call carries its own scope (agent, user, …) so files are namespaced on disk while a human can still browse and hand-edit the vault directly with any editor (Obsidian works well for it). The name comes from Muninn, Odin's raven "memory" — twin to Huginn, "thought" — a fitting name for a long-term memory server.

> **Status: released.** The current capability specs live under [`openspec/specs/`](openspec/specs/); proposed and archived changes live under [`openspec/changes/`](openspec/changes/).

## What it does

- Exposes a small, generic tool surface (thirteen tools — see [Tools](#tools)).
- Speaks the official MCP protocol over both **HTTP** (default, `127.0.0.1:8000`) and **stdio** via the [`rmcp`](https://crates.io/crates/rmcp) SDK.
- Keeps private and shared channels under one managed folder. Each managed note has a stable ID.
- Writes atomically (temp-file + fsync + rename), prevents path traversal, honours `.ignore`/`.gitignore`/`.obsidianignore` (nested, per-directory) and hidden-file filters, and keeps all logs on stderr.

See [`docs/security.md`](docs/security.md) for the trust model.
For independent API and Search rollouts, see [distributed roles](docs/distributed.md). The default `muninn` binary still runs standalone.

## Install

```sh
cargo install muninn            # from crates.io (once published)
cargo install --path .            # from a checkout
```

Pre-built release binaries for `x86_64-unknown-linux-gnu`, `aarch64-apple-darwin`, and `x86_64-pc-windows-msvc` are attached to each tagged release.

## Container image

A minimal multi-arch image (`linux/amd64`, `linux/arm64`) is published to the GitHub Container Registry on every tagged release. It is a statically linked binary on `scratch` (no shell or OS userland) running as a non-root user.

```sh
docker pull ghcr.io/progamesigner/muninn:latest
```

Tags per release: `:<version>` (e.g. `:0.1.0`), the moving `:latest`, and an immutable `:sha-<gitsha>`.

The published image is built with the [tantivy recall backend](#recall) and defaults `MUNINN_RECALL_BACKEND=tantivy`, so BM25 recall works out of the box; set `MUNINN_RECALL_BACKEND=simple` (or `off`) to opt out. The lightweight `simple` backend is not published as an image — build it from source (`cargo build`) or use a [release binary](#install).

Run a single writer with a vault mounted at `/vault` (the image sets `MUNINN_ROOT_DIR=/vault`, provides `/run/muninn/locks` as its lock volume, and binds the HTTP transport to `0.0.0.0:8000`):

```sh
# The mounted vault must be writable by the image's non-root UID (65532).
docker run --rm -p 8000:8000 \
  -e MUNINN_HTTP_BEARER=change-me \
  -v "$PWD/vault:/vault" \
  ghcr.io/progamesigner/muninn:latest
```

Set `MUNINN_HTTP_BEARER` for any deployment reachable off-host — the endpoint is otherwise unauthenticated (a startup `WARN` is logged). Override any [configuration variable](#configuration) with `-e`.

**Per-tenant scoped tokens.** When one server is shared by several agents, mount a tokens file and set `MUNINN_HTTP_TOKENS_FILE` so each client's bearer is confined to its own scopes (see [docs/security.md](docs/security.md) for the grant model):

```sh
# tokens.json: { "tokens": [ { "token": "…", "scopes": { "agent": "jarvis", "user": "*" } } ] }
docker run --rm -p 8000:8000 \
  -e MUNINN_HTTP_TOKENS_FILE=/run/secrets/tokens.json \
  -v "$PWD/tokens.json:/run/secrets/tokens.json:ro" \
  -v "$PWD/vault:/vault" \
  ghcr.io/progamesigner/muninn:latest
```

**Reachable by hostname (Kubernetes, ingress).** The http transport applies DNS-rebinding protection and, by default, only accepts the loopback hosts `localhost`, `127.0.0.1`, and `::1` in the inbound `Host` header. When clients reach the server through a Kubernetes Service DNS name or an ingress hostname, set `MUNINN_HTTP_ALLOWED_HOSTS` to those hostnames or every request is rejected with `403`:

```sh
docker run --rm -p 8000:8000 \
  -e MUNINN_HTTP_BEARER=change-me \
  -e MUNINN_HTTP_ALLOWED_HOSTS=muninn.default.svc.cluster.local,muninn.example.com \
  -v "$PWD/vault:/vault" \
  ghcr.io/progamesigner/muninn:latest
```

A bare hostname matches any port; add `:port` to pin one. The single value `*` disables `Host` validation entirely — only appropriate when an upstream proxy or ingress already enforces `Host` trust.

**Health checks.** The image has no shell, so it cannot carry a Docker `HEALTHCHECK`. Probe the HTTP routes from your orchestrator instead. There are two: `GET /healthz` (liveness — succeeds as soon as the process is up, never gated on the recall index) and `GET /readyz` (readiness — `503` until the recall index has finished its eager build, `200` thereafter, or immediately when recall is disabled). Both are reachable without a bearer token.

```yaml
# Kubernetes — the kubelet probes over HTTP, nothing runs inside the container.
livenessProbe:
  httpGet: { path: /healthz, port: 8000 }
readinessProbe:
  httpGet: { path: /readyz, port: 8000 }
# A long cold build over a large vault fits a startupProbe with a high
# failureThreshold, after which liveness/readiness take over. To make restarts
# cheap instead of merely survivable, persist the index — see
# "Persistent recall index".
startupProbe:
  httpGet: { path: /readyz, port: 8000 }
  failureThreshold: 60
  periodSeconds: 5
```

A Docker Compose `healthcheck:` runs its command *inside* the container and so cannot work against this image (no shell, no `wget`/`curl`). Probe `/healthz` from outside instead — the orchestrator, a sidecar, or an external monitor.

Every published image carries the full set of dynamic OCI labels (`org.opencontainers.image.{created,revision,version,title,description,source,url,authors,documentation,vendor}`):

```sh
docker inspect ghcr.io/progamesigner/muninn:latest -f '{{json .Config.Labels}}'
```

## Quick start

```sh
# HTTP transport (default), loopback, no auth — ideal for local development.
MUNINN_ROOT_DIR=/path/to/vault muninn

# Inspect the effective configuration without starting the server.
MUNINN_ROOT_DIR=/path/to/vault muninn --print-config
```

## Write locks and upgrades

MCP calls take a shared lock on `notes.lock` for reads and an exclusive lock for
mutations. This keeps path lookup and ID allocation consistent across processes.
Each call scans managed filenames to detect moves made in Obsidian. Changing the
set of managed paths invalidates indexed link targets, so the next reconciliation
rechecks note bodies. Unchanged vaults can reuse persisted indexes after restart.

Each file mutation also uses a process-local mutex and an OS advisory file lock for the
same stripe: CAS, full writes, append, edit, properties, delete, rename and batch
writes. The stripe is FNV-1a 64-bit over the UTF-8 **actual vault-relative path**
(including rendered scope, with `/` separators), modulo `MUNINN_LOCK_STRIPES`. Different paths may
collide and serialize. Multi-file operations acquire unique stripe IDs in ascending
order. A rename checks its source and referrer snapshots under that lock set and
returns `conflict` if another writer changed them during planning. Batch calls
and rename remain nontransactional across files; a crash can leave a completed
prefix. Each file still uses temp-file, fsync and atomic rename.

The container image uses `/run/muninn/locks`. Native Linux builds default to
`$XDG_RUNTIME_DIR/muninn/locks/<id>` when the runtime path is absolute.
Otherwise Linux and macOS use `muninn-<uid>/locks/<id>` under the system
temporary directory. Windows uses `muninn/locks/<id>` there. The ID is the
SHA-256 digest of the canonical vault path. If writers use different accounts,
runtime directories, containers or mount paths, set `MUNINN_LOCK_DIR` explicitly
to the same shared storage. Exclude active locks from temporary file cleanup.

The lock directory contains at most one file per stripe, plus `layout`,
`layout.lock` and `notes.lock`. Initialization can additionally leave one `layout.pending` after
a crash, which the next initializer replaces. The default is at most 259 steady
files, regardless of note count. Each lock manager has exactly 256 mutexes by
default and at most one open stripe descriptor per mutex; descriptors close when
the operation returns, errors or unwinds. Initialization holds at most three
additional descriptors. The layout records the hash protocol and stripe count,
and concurrent initializers serialize before publishing it atomically.

Keep the lock directory writable only by trusted operators and Muninn. Do not
remove or replace lock files, change the directory, or change the stripe count
while any writer is running. To upgrade, **stop every old writer first**, configure
one shared lock directory, then start the new writers. The per-note `.cas-lock`
protocol has been removed completely; old and new writers cannot safely overlap.
Old sidecars are ignored and may be removed only while all writers are stopped.
To change stripe count later, stop all writers and use a fresh lock directory.
No automatic sidecar cleanup touches vault data.

For a single Kubernetes Pod, use a `Recreate` Deployment with a memory-backed
lock volume. This fragment assumes the vault PVC already exists:

```yaml
spec:
  replicas: 1
  strategy:
    type: Recreate
  template:
    spec:
      securityContext:
        runAsUser: 65532
        runAsGroup: 65532
        fsGroup: 65532
      containers:
        - name: muninn
          image: ghcr.io/progamesigner/muninn:latest
          env:
            - { name: MUNINN_ROOT_DIR, value: /vault }
            - { name: MUNINN_LOCK_DIR, value: /run/muninn/locks }
            - { name: MUNINN_LOCK_STRIPES, value: "256" }
          volumeMounts:
            - { name: vault, mountPath: /vault }
            - { name: locks, mountPath: /run/muninn/locks }
      volumes:
        - name: vault
          persistentVolumeClaim:
            claimName: muninn-vault
        - name: locks
          emptyDir:
            medium: Memory
            sizeLimit: 4Mi
```

The 4 MiB example is for 256 stripes; higher counts need more inode and directory
metadata capacity. A Pod-local `emptyDir` or Docker anonymous volume is safe only
when it covers **all** writers of that vault. Multiple Pods, containers, stdio
sidecars or host processes must mount the **same lock files** with the same rules;
sharing only the vault does not coordinate writes. Give each vault its own lock
directory. Use a case-sensitive, Unicode-normalization-sensitive vault filesystem with
cross-client advisory locks and atomic rename. Case-insensitive or Unicode-normalizing
mounts can alias different path keys and are outside this protocol’s guarantees.
Test the filesystem semantics on the actual shared mount before deployment.
Locking does not coordinate editors that ignore the protocol. Ordinary full writes
still replace earlier content in lock acquisition order; read-modify-write calls
preserve concurrent updates. Memory-backed locks avoid persistent lock I/O but
note temp files and fsync still use the vault filesystem.

A previous Linux comparison of stripe locks alone over 32,768 distinct paths reduced retained
lock files from 32,768 to 258 (about 127× fewer) and mutexes from 32,768 to 256.
Cold acquisition took 4,103 ms with per-target files versus 363 ms with stripes;
warm acquisition took 359 ms versus 323 ms. These are single-machine synthetic
results, excluding note writes and fsync; they do not establish an end-to-end
throughput gain on a vault or shared filesystem.

## Configuration

Everything is configured through environment variables. Every CLI flag mirrors — and overrides — the matching variable (`--root-dir`, `--policy`, `--http-bind`, …). Only `MUNINN_ROOT_DIR` is required.

| Variable | Default | Description |
|---|---|---|
| `MUNINN_ROOT_DIR` | *(required)* | Absolute path to the vault root. Must exist, be a directory, and be canonicalisable. |
| `MUNINN_LOCK_DIR` | [Platform default](#write-locks-and-upgrades) | Absolute directory shared by every writer of the same vault. Must be separate from both the vault and recall index, including ancestor paths and symlink aliases. Invalid overrides fail startup. |
| `MUNINN_LOCK_STRIPES` | `256` | Integer from 1 to 65536, including non-powers of two. All writers must agree; an existing layout with different rules fails startup. |
| `MUNINN_AGENTS_DIR` | `Agents` | Relative path to the folder containing all channels. The vault root is invalid. |
| `MUNINN_CHANNELS_FILE` | *(unset)* | JSON file declaring [shared channels](#channels) and their access rules. Read once at startup. Unset leaves only private channels. |
| `MUNINN_VFS_SCHEME` | `<agent>.<user>` | Each placeholder becomes a required scope parameter on every tool call. At least one placeholder is required. |

| `MUNINN_SESSION_CONTEXT_TEMPLATE_FILE` | `<root>/AGENT_SESSION_CONTEXT.md` | Path to the global full session-context template (see [Session context](#session-context)). Relative paths resolve against the vault root. Need not exist — falls back to the compiled-in default. |
| `MUNINN_SESSION_BOOTSTRAP_TEMPLATE_FILE` | `<root>/AGENT_SESSION_BOOTSTRAP.md` | Path to the global lean session-bootstrap template (see [Session context](#session-context)). Relative paths resolve against the vault root. Need not exist — falls back to the compiled-in default. |
| `MUNINN_MEMORY_LAYOUT_TEMPLATE_FILE` | `<root>/AGENT_MEMORY_LAYOUT.md` | Path to the global memory-layout template (see [Session context](#session-context)). Relative paths resolve against the vault root. Need not exist — falls back to the compiled-in default. |
| `MUNINN_MEMORY_CONVENTIONS_FILE` | `<root>/AGENT_MEMORY_CONVENTIONS.md` | Path to the global memory-conventions file, appended after the layout (see [Session context](#session-context)). Relative paths resolve against the vault root. Need not exist — nothing is appended. |
| `MUNINN_POLICY` | `namespaced` | One of `scoped`, `namespaced`, `readonly`, `readwrite` (see [Policies](#policies)). |
| `MUNINN_TRANSPORT` | `http` | `http` or `stdio`. |
| `MUNINN_HTTP_BIND` | `127.0.0.1:8000` | HTTP bind address (http transport only). |
| `MUNINN_HTTP_BEARER` | *(unset)* | If set, `POST/GET /mcp` requires `Authorization: Bearer <token>`. The static bearer carries the all-scopes grant. When both this and `MUNINN_HTTP_TOKENS_FILE` are unset → unauthenticated (a startup `WARN` is logged). |
| `MUNINN_HTTP_TOKENS_FILE` | *(unset)* | Path to a JSON file mapping bearer tokens to per-scope grants: `{ "tokens": [ { "token": "…", "scopes": { "agent": "jarvis", "user": "*" } } ] }`. Grant keys must be the active scheme's placeholders; values are exact strings or `*`; duplicate tokens union their grants. Requests presenting a scoped token may only name scopes its grant covers (`scope_denied` / HTTP `403` on `/v1/context` otherwise); unknown bearers get `401`. Read once at startup (rotation requires a restart); invalid files fail startup; token values never appear in logs or `--print-config`. Ignored under the `stdio` transport. |
| `MUNINN_HTTP_ALLOWED_HOSTS` | *(unset)* | Comma-separated `Host` allow-list for the http transport's DNS-rebinding protection. Unset → loopback only (`localhost`, `127.0.0.1`, `::1`). List the cluster/ingress hostnames clients use (e.g. `muninn.default.svc.cluster.local,muninn.example.com:8000`); a bare hostname matches any port. The single value `*` disables `Host` validation (logs a `WARN`) — only for deployments that terminate `Host` trust at an upstream proxy. |
| `MUNINN_TIMEZONE` | `UTC` | IANA timezone used to date diary entries. |
| `MUNINN_HONOR_IGNORE_FILES` | `true` | Honour `.ignore` / `.gitignore` / `.obsidianignore` (nested, composed per-directory like `git`) for list and direct addressing. Strict boolean (`true`/`false`). |
| `MUNINN_INCLUDE_HIDDEN` | `false` | Include dotfiles/dot-directories. Strict boolean. |
| `MUNINN_INCLUDE_HIDDEN_GLOBS` | *(empty)* | Comma-separated gitignore-style globs (relative to the vault root) whose matches — and their whole subtree — are exempt from hidden filtering while other dotfiles stay excluded. E.g. `.obsidian/**,**/.config`. Ignore-file rules still apply unless also disabled. |
| `MUNINN_PRUNE_EMPTY_DIRS` | `true` | Remove the parent folders that `delete_memory_note` and `rename_memory_note` leave empty, up to the vault root, agents folder, or per-scope root. Folders that still hold anything, including hidden or ignored files, are kept. Strict boolean. |
| `MUNINN_LOG` | `warn,muninn=info` | `tracing` env-filter directive. Logs always go to stderr. |
| `MUNINN_RECALL_BACKEND` | `simple` | Content-recall backend: `simple` (case-insensitive substring + regex), `tantivy` (BM25 ranking + frontmatter property filters; requires the `recall-tantivy` build feature, else falls back to `simple`), or `off` (no `recall_memory_notes` tool). |
| `MUNINN_RECALL_WATCH_DEBOUNCE_MS` | `500` | Filesystem-watcher debounce window for external edits. |
| `MUNINN_RECALL_REGEX_SCAN_BYTES` | `67108864` | Byte cap on a regex-only recall scan before it truncates (the result is flagged). |
| `MUNINN_RECALL_MAX_RESIDENT_SCOPES` | `256` | Cap on resident per-scope indexes before idle ones are evicted (they rebuild on next use). |
| `MUNINN_RECALL_FRESHNESS_MS` | `2000` | How long an index stays fresh before a query re-runs the stat-diff reconcile (the watcher can mark it dirty sooner). |
| `MUNINN_RECALL_INDEX_DIR` | *(unset)* | Directory for persistent on-disk recall indexes, so a restart re-reads only what changed while the server was down instead of rebuilding from the whole vault (see [Persistent recall index](#persistent-recall-index)). Unset — the default — keeps every index in memory and writes no index data to disk. Must be an absolute path **outside** the vault root (a path inside it fails startup: the vault watcher would see every index write). `tantivy` backend only; under `simple` it is ignored with a startup `WARN`. One writer per directory. |

### VFS scheme

With the default scheme and scope `{agent: "jarvis", user: "tony.work"}`, the caller sees the following paths. The first folder under `Agents/` selects the channel, so tools need no separate channel argument.

| MCP path | File in the vault |
|---|---|
| `Agents/@/PERSONA.md` | `Agents/@jarvis.tony~2ework/PERSONA.01abcd2345ef6789.md` |
| `Agents/@/topics/plan.md` | `Agents/@jarvis.tony~2ework/topics/plan.1234567890abcdef.md` |
| `Agents/team/plan.md` | `Agents/team/plan.234567890abcdefg.md` |
| `Actions/plan.md` | `Actions/plan.md` |

Pass raw scope values to MCP. Muninn encodes each component separately before joining them with dots. Lowercase ASCII letters, digits, `_` and `-` stay unchanged. Each other UTF-8 byte becomes `~` and two lowercase hex digits. A dot becomes `~2e`, a literal tilde becomes `~7e`, and uppercase letters remain distinct on case-insensitive disks. Values containing slashes, backslashes or NUL and the values `.` and `..` are invalid.

### Upgrading from v1.7.0

Stop all writers, including sync clients, and back up the vault. **Files left in
the old `Channels/` directory fall under the outside policy and may become
readable by other scopes.** Keep the old server stopped until you either finish
the cutover or restore both source trees.

Run the offline commands with the same VFS scheme as the server. The first
command previews the conversion without creating any files. The other commands
require fresh output paths. Keep the output and the report outside the live vault.

```sh
muninn migrate --root-dir /vault --channels-file /config/channels.json
muninn migrate --root-dir /vault --channels-file /config/channels.json --output /staging/new
muninn migrate-acl --input /config/channels.json --output /staging/channels.json
```

The converter reads Markdown under `Agents/` and `Channels/`, allocates an ID
for each note, then rewrites links and verifies the staged files. It checks
personal filenames for collisions without changing personal notes. Symlinks,
unsupported files, ambiguous scope folders and duplicate destinations stop
the conversion. For an old folder such as `jarvis.tony.work`, supply
`--scope-map '{"jarvis.tony.work":{"agent":"jarvis","user":"tony.work"}}'`.
An explicit mapping accepts unsuffixed Markdown and can include a `prefix`
such as `legacy/import` under the selected private channel.

Review `migration.json` in the staging directory. It maps old paths to new
paths and lists unresolved references by source. Ambiguous, missing or
inaccessible managed targets stay unchanged. Use the deployed ACL for the
access checks. The ACL converter preserves grants and updates channel paths.
Protect both outputs as private information.

Verify the file counts, IDs, links and permissions. Move the original trees
outside the vault, install the staged `Agents/` tree and the updated ACL,
then start v1.8.0. Keep the report and backup outside the vault. To roll back
before accepting writes, stop the server and restore the original trees, ACL
and binary together. The server has no compatibility mode.

## Tools

| Tool | Purpose |
|---|---|
| `list_memory_notes` | Paginated listing of virtual paths visible to the scope (`limit` default 200, max 1000; opaque `cursor`; optional `path_prefix`, relative to the agents folder or to the vault root). |
| `read_memory_note` | Read a note by virtual path. Optional `include_version: true` adds an opaque version of the full stored snapshot, composing with line ranges and backlinks. Default responses are unchanged. |
| `read_memory_notes` | Read 1–20 notes in one call. Returns one `notes` entry per requested path, in request order: `{ path, content }` on success or `{ path, error: { code, message } }` on failure. Per-path semantics match `read_memory_note`; a per-path failure never fails the call (only malformed arguments do). |
| `write_memory_note` | Atomic full-file write (or verbatim append with `append: true`); returns the byte count. Optional `expected_version` / `expected_absent: true` enables CAS writes and returns `{ bytes_written, version }` (required for `AGENTS.md`). |
| `write_memory_notes` | Write 1–20 notes in one call, validated all-or-nothing before writes; supports cross-links within the batch and core root files except `AGENTS.md`. |
| `edit_memory_note` | Atomic search/replace; the search string must occur exactly once in the note as `read_memory_note` returns it, links included. Optional `expected_version` enables CAS edits (required for `AGENTS.md`). |
| `delete_memory_note` | Delete a single file, then remove the folders it left empty (see `MUNINN_PRUNE_EMPTY_DIRS`). Core root files cannot be deleted. |
| `rename_memory_note` | Move a note from `path` to `new_path`, rewriting every visible incoming link (aliases, headings, and embeds preserved) and the note's own self-references to resolve to the new location. The destination must not already exist (`destination_exists`); core root files cannot be moved. |
| `read_note_properties` | Read a note's frontmatter properties as a JSON object in `{ properties }`. Absent, unterminated, or malformed frontmatter yields an empty object — never an error. Read gating matches `read_memory_note`; root core files are readable. |
| `update_note_properties` | Merge a JSON object into a note's frontmatter atomically under the per-target lock: each key is upserted with its JSON value, an explicit `null` deletes a key, and the body stays byte-identical. Supported on core root files too (enforcing line/byte caps, and requiring `expected_version` for `AGENTS.md`). Returns the full post-update `{ properties }` (plus `version` on CAS updates). |
| `load_session_context` | Render the scope's session-context (see [Session context](#session-context)); returns `{ rendered, missing }`. Optional `include_layout: true` appends the layout and conventions document. |
| `append_diary_entry` | Append a timestamped section to `diary/<YYYY-MM-DD>.md`; a newly created file opens with a `# <YYYY-MM-DD>` H1, and an optional `title` makes the heading `## <HH:MM:SS> — <title>`. |
| `recall_memory_notes` | Search notes by content within the caller's visible set; returns ranked `{ path, score (0–1), snippets, modified_at }`. `filters` (frontmatter properties) is a required argument — pass `[]` for none. Supply at least one of `query` (full-text), `regex`, a non-empty `filters`, or the `modified_after`/`modified_before` time bounds. Paginated like `list_memory_notes`. Present unless `MUNINN_RECALL_BACKEND=off`. |

Every tool's input schema includes the scope parameters derived from the active scheme; introspect them via the standard MCP `tools/list` call.

### Recall

`recall_memory_notes` finds notes by content so an agent need not list-and-read to locate them. It is backed by an **in-memory** index by default, the way Obsidian works — nothing is written to disk; the index is built eagerly at startup, updated synchronously on the server's own writes, and reconciled against external edits by a filesystem watcher with a stat-diff backstop. The index is disposable: delete the process and it rebuilds from the vault. On a large vault that rebuild can be expensive enough to matter at restart, which is what [`MUNINN_RECALL_INDEX_DIR`](#persistent-recall-index) addresses.

Isolation is **structural**: each scope has its own index plus one shared-region index, so a query opens only the caller's index and (policy permitting) the shared one — another scope's content is unreachable, not merely filtered.

Two backends, selected by `MUNINN_RECALL_BACKEND`:

- **`simple`** (default) — case-insensitive substring `query` and `regex`. No ranking beyond match count; frontmatter property `filters` return `unsupported`.
- **`tantivy`** — BM25-ranked full-text, snippet generation, and frontmatter property `filters` (`eq`, `contains`, `exists`, numeric/lexical comparisons). Requires building with the feature; otherwise the server logs a fallback to `simple`:

  ```sh
  cargo build --release --features recall-tantivy
  ```

Cross-index scores are normalized to 0–1 per index before merging. On a large vault the eager cold build is gated by `GET /readyz` (see [Container image](#container-image)); a regex-only query is byte-capped and flags truncation in its result.

Every hit carries `modified_at` (RFC 3339, UTC), and the optional `modified_after`/`modified_before` arguments bound results by modification time. Each accepts an RFC 3339 timestamp or a bare `YYYY-MM-DD` date interpreted as start of day in `MUNINN_TIMEZONE`, forming a half-open interval (`modified_after ≤ mtime < modified_before`). A time bound is a sufficient predicate on its own: with no `query`/`regex`/`filters`, hits come straight from the in-memory manifest with no content scan, ordered by `modified_at` descending with `score: 1.0` and empty snippets — "what did I work on recently?" costs no reads. Combined with a content predicate, the bounds filter the hits and score ordering stands. The compared time is the filesystem mtime — restores and sync tools may carry old timestamps — and the behavior is identical on both backends.

Inside the agents folder the root level is **whitelisted**: only the seven core files (`PERSONA.md`, `PROMPT.md`, `RULES.md`, `USER.md`, `MEMORY.md`, `HEARTBEAT.md`, `AGENTS.md`) may be written or edited there via the generic note tools (`write_memory_note`, `write_memory_notes`, `edit_memory_note`, `update_note_properties`), with line/byte caps and CAS enforced automatically. Any other root-level path is rejected with `path_not_permitted`, and core root files cannot be deleted or renamed. Reads of root files remain allowed.

#### Collaboration briefs

`AGENTS.md` holds recent agreements, summaries, and links for one scope. Current tasks and progress belong in `HEARTBEAT.md`; detailed knowledge stays in canonical notes. The brief is optional and is not included in foundational session context or its onboarding missing-file list. Personal command templates live under `commands/<name>.md` relative to the agents folder.

Read the brief using `read_memory_note` with `include_version: true`, then pass that exact version to `write_memory_note`, `edit_memory_note`, or `update_note_properties`. For an absent brief, pass `expected_absent: true` to `write_memory_note` instead. A conflict is an MCP error result with `code: "conflict"`; read again before deciding whether to retry. Batch writes, appends, deletes, renames, and incoming-link rewrites cannot change the brief. The byte cap applies both before and after wikilink expansion.

Versions identify stored bytes (SHA-256), not ordered revisions: identical content has an identical version, including after an A-to-B-to-A sequence. Comparison and replacement hold the same [striped write locks](#write-locks-and-upgrades) used by ordinary writes. Independent Muninn processes sharing a vault must share those locks. External editors must cooperate with the locking protocol to obtain the same guarantees.

#### Persistent recall index

Set `MUNINN_RECALL_INDEX_DIR` (tantivy backend only) to keep the indexes on disk across restarts. Each region's index is memory-mapped under that directory, and every document additionally stores its source file's mtime and size — so opening a persisted index also recovers the reconcile manifest, and startup becomes "open the index, stat-walk the vault, re-index only what changed while the server was down" instead of reading and tokenizing everything. Recall results are identical either way; only the time to `GET /readyz` differs.

Unset is the default and behaves exactly as before: memory only, nothing written to disk. Rolling back is just unsetting the variable — nothing on disk is needed to start in memory-only mode, and a leftover index directory is inert.

The layout is `<index_dir>/<fingerprint>/<region>/`, where the fingerprint covers the index format version plus the configuration that shapes what gets ingested (`MUNINN_VFS_SCHEME`, `MUNINN_AGENTS_DIR`, and the visibility settings). Change any of those, or upgrade to a server with a newer index format, and the old fingerprint directory is deleted and the index rebuilt — a persisted index is never read under a configuration it was not built for. The same fallback covers damage: an index that cannot be opened, or whose schema does not match, is wiped and rebuilt with a `WARN`. The process does not exit, and it never serves results from a foreign or half-read index.

Operational constraints:

- **One writer per directory.** tantivy takes a writer lock per index, so two server processes must not share one index directory. Give each replica its own.
- **Absolute, and outside the vault root.** The vault watcher watches the root recursively; index writes inside it would mark the engine dirty on every commit. A path inside the vault fails startup with a message naming both variables.
- **Disk sizing.** Budget roughly the size of the vault's indexable text, plus headroom for segment merges — 2–3× the text size is a safe starting point for a volume. Stale fingerprint directories are pruned at startup, so disk use does not accumulate across upgrades or configuration changes.

In Kubernetes an `emptyDir` is usually the right volume: it survives the container restarts a liveness kill causes (the case where a slow cold build hurts most) and is discarded when the pod is rescheduled, which pays one full rebuild — correct by construction, since a fresh pod may land on a different node.

```yaml
volumes:
  - name: recall-index
    emptyDir:
      sizeLimit: 2Gi
containers:
  - name: muninn
    env:
      - { name: MUNINN_RECALL_BACKEND, value: tantivy }
      - { name: MUNINN_RECALL_INDEX_DIR, value: /var/lib/muninn/index }
    volumeMounts:
      - { name: recall-index, mountPath: /var/lib/muninn/index }
```

Watch the `recall index ready` log line's `elapsed` field to see the payoff: the second start over an unchanged vault should reach ready in a fraction of the cold build's time.

### Cross-note links

A short link such as `[[plan]]` searches the source channel. Use `[[topics/plan]]` to disambiguate within that channel. Use `[[Agents/team/plan]]` to select another channel or `[[/Actions/plan]]` for a vault note outside the managed folder. A missing local target stays local.

For the private example above, Muninn stores `[[plan.1234567890abcdef|plan]]` and returns `[[Agents/@/topics/plan|plan]]` to MCP. It preserves aliases, headings and embeds. Markdown links use paths with the `.md` extension. Edits match the MCP view.

Every reader of the source must be able to read the target. Muninn checks this when writing and renaming notes. After an external move, it checks stored IDs against the current channel permissions before returning content.

## Session context

A **session-context template** weaves the five foundational files (`PERSONA`/`PROMPT`/`RULES`/`USER`/`MEMORY`) together with operator prose into a single rendered bootstrap. It is an ordinary markdown document with `{{…}}` placeholders:

- `{{files.persona}}`, `{{files.prompt}}`, `{{files.rules}}`, `{{files.user}}`, `{{files.memory}}` — the foundational file contents (a missing file renders a sentinel)
- `{{scope.<key>}}` — a scope value (e.g. `{{scope.agent}}`); `<key>` is any scheme placeholder
- `{{agents_dir}}` and `{{agents_prefix}}` — the private channel path (`Agents/@`) and its slash-terminated prefix
- `{{channels}}` (layout only) — a `## Channels` section listing the [channels](#channels) the scope can read, each marked read/write or read-only; empty when there are none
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

Nothing errors on absence — a fresh vault renders an instructions-only bootstrap. Unknown `{{…}}` tokens are left literal. The renders are exposed through MCP resources/prompt/tool and plain-HTTP endpoints:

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

### `GET /v1/context`, `/v1/bootstrap`, `/v1/layout`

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

To bootstrap this context automatically at the start of every session — via a Claude Code / Codex `SessionStart` hook, an opencode plugin, or the MCP fallback for other clients — see [`docs/session-context-hooks.md`](docs/session-context-hooks.md).

## Policies

The server policy controls private channels and notes outside the managed folder.

| Policy | Private channel | Outside agents folder |
|---|---|---|
| `scoped` | own-scope read/write | **denied** |
| `namespaced` *(default)* | own-scope read/write | read-only |
| `readonly` | own-scope read-only | read-only |
| `readwrite` | own-scope read/write | read/write |

Anything resolving outside the vault root is always denied.

Shared [channels](#channels) use their own ACLs. The `readonly` policy disables writes everywhere. The other policies leave shared channel access to the ACL.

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

Channel paths must sit inside the channels folder, must not nest or repeat (compared case-insensitively), must not contain hidden (dot-prefixed) segments, and must not overlap the agents folder. `write_memory_note` and `edit_memory_note` take `expected_version`, so agents that write the same channel note can avoid overwriting each other.

## Client configuration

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

## Human-in-the-loop editing

In Obsidian, keep the final `.<id>.md` when moving or renaming a managed note. The ID consists of 16 random lowercase Crockford Base32 characters. The destination folder determines who can read the note. Keep Obsidian's link updates enabled when changing the basename. To make a copy, create a new note through MCP so it receives a fresh ID. Duplicate IDs and duplicate virtual paths cause errors. Files without IDs are invisible inside the managed folder.

## Development

```sh
cargo fmt --all
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all-features
```

## License

The source code and documentation for Muninn are licensed under the [Apache License 2.0](LICENSE). Third-party materials retain their own licenses.

Copyright (c) 2026 Yang Sheng Han
