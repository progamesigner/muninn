# Security & trust model

This document describes what `muninn` guarantees, what it deliberately does not
guarantee in v1, and how to widen or narrow its visibility.

## Threat model at a glance

| Concern | Stance |
|---|---|
| Claimed scope keys (`agent`, `user`, …) | **Bound to the bearer when `MUNINN_HTTP_TOKENS_FILE` is set** (HTTP transport): each token may only name the scopes its grant covers. Without a tokens file, scope keys are trusted claims, as in v1. |
| Path traversal (`..`, absolute paths, symlink escape) | **Prevented.** Structurally impossible to escape the vault root. |
| Private channel access | The resolver maps `Agents/@/` to the caller’s encoded scope. |
| Cross-scope links | Muninn rejects a link when the source has readers who cannot read the target. |
| Writes into human-owned regions | **Governed by policy.** Denied unless the active policy permits it. |
| HTTP endpoint exposure | **Optional static bearer token and/or per-tenant scoped tokens.** Loopback-only by default. |

## Scope keys: trusted by default, bound to the bearer with scoped tokens

Scope keys are supplied **per tool call**, not per session. By default they are
trusted claims: a single server process serves many agents concurrently with no
session handshake, and any client that clears the endpoint gate may name any
scope. That is fine for a loopback sidecar whose clients are all launched by the
same operator — and dishonest for a shared server reachable over the network.

For the shared deployment, the HTTP transport supports **per-tenant scoped
tokens** via `MUNINN_HTTP_TOKENS_FILE`, a JSON file mapping bearer tokens to
scope grants:

```json
{
  "tokens": [
    { "token": "jarvis-secret", "scopes": { "agent": "jarvis", "user": "*" } },
    { "token": "ops-secret",    "scopes": { "agent": "friday", "user": "tony" } }
  ]
}
```

- Grant keys MUST be exactly the active scheme's placeholders; each value is an
  exact string or the total wildcard `*` (partial patterns like `"t*"` are
  rejected at startup). A token listed in several entries gets the union of its
  entries — a request is permitted when at least one entry matches every key.
- **Authentication** happens in the transport middleware: when the tokens file
  is configured, every request to `/mcp` and `/v1/context` must present either a
  configured scoped token or the static `MUNINN_HTTP_BEARER` (which keeps its
  semantics as the operator token and carries the all-scopes grant); anything
  else is `401`. The probe routes stay open.
- **Authorization** happens at scope validation, where every scoped surface
  already funnels: a `tools/call`, the `session-context` resource and prompt,
  and `GET /v1/context` each check the requested scope keys against the
  presenting token's grant. A mismatch is the `scope_denied` domain error
  (HTTP `403` on `/v1/context`), rejected **before any path resolution or IO**.
  The message names the offending key and never enumerates valid grants.
- The file is read once at startup; an unreadable or invalid file is a startup
  error, not a silently open server, and token values never appear in logs or
  `--print-config` output. **Rotation requires a restart** — grants are
  resolved per request from the startup table, so a token dropped from the file
  stops authorizing on the next restart, even on already-open sessions.
- Standard secret-mount practice applies: keep the file readable only by the
  server's user (e.g. a Kubernetes `Secret` volume).

Without a tokens file, `MUNINN_HTTP_BEARER` alone still protects only the
**endpoint**, not individual tenants — a coarse gate, not per-scope
authorization. The stdio transport is unchanged either way: the launching
process owns the vault, so process-level trust applies by design.

> **Operational guidance:** for shared or remote deployments, configure
> `MUNINN_HTTP_TOKENS_FILE` so every client is confined to its own scopes, and
> reserve `MUNINN_HTTP_BEARER` for operator tooling. Expose an
> unauthenticated or static-bearer-only server just to clients you trust to
> honestly declare their own scope.

The HTTP transport also enforces **DNS-rebinding protection** on the inbound
`Host` header. By default only loopback hosts (`localhost`, `127.0.0.1`, `::1`)
are accepted; off-host clients addressing the server by a Kubernetes Service DNS
name or ingress hostname must be allow-listed via `MUNINN_HTTP_ALLOWED_HOSTS`,
or their requests are rejected with `403`. Keep the list as tight as the
deployment allows; reserve the `*` opt-out for cases where an upstream proxy or
ingress already validates `Host`.

## Traversal is not trusted

Every client-supplied virtual path is validated and normalised:

- empty paths, embedded NUL bytes, absolute paths, and any `..` component are
  rejected before resolution;
- after resolution, the deepest existing ancestor of the target is canonicalised
  and must lie within the canonical vault root — this catches `..` survivors and
  **symlink escapes** (a symlink inside the vault pointing outside is refused);
- anything resolving outside the vault root is always denied, regardless of policy.

## Private channels and links

The virtual prefix `Agents/@/` selects the caller's private channel. For example,
`jarvis` and `tony.work` map to `Agents/@jarvis.tony~2ework/`. Encoding each
component before joining prevents dots inside values from changing the scope.
Callers cannot select a different private folder by spelling its physical path.

A managed note's ID identifies the note across moves. Its current folder controls
access. Muninn checks the source's readers against the target's readers before
writing links. An external move can invalidate an existing link. In that case
Muninn withholds the referring content until the link or permissions are repaired.
Anyone with direct filesystem access can bypass the MCP policy.

## The four policies and their guarantees outside the agents folder

The policy governs two regions: **inside** the agents folder and **outside** it but
still within the vault root. Channels form a third region, described in the next
section. One server-wide policy (`MUNINN_POLICY`) governs both:

| Policy | Inside agents folder | Outside agents folder |
|---|---|---|
| `scoped` | own-scope read/write | **denied** (`path_not_permitted`) |
| `namespaced` *(default)* | own-scope read/write | read-only (writes → `write_denied`) |
| `readonly` | own-scope read-only | read-only (writes → `write_denied`) |
| `readwrite` | own-scope read/write | read/write |

The distinction between the two refusal codes is deliberate: a region that is
entirely unreachable (`scoped` outside) reports `path_not_permitted` and does not
confirm whether a file exists; a region that is readable but not writable reports
`write_denied`. When the agents folder is the vault root (`MUNINN_AGENTS_DIR=.`),
the "outside" region is empty and that column has no effect.

## Channels

Shared channels are direct children of `MUNINN_AGENTS_DIR` with per-scope ACLs in `MUNINN_CHANNELS_FILE`.

- **Default deny.** Any path in the managed folder that no private or shared channel
  covers is unreachable: hidden from listings and recall, and `path_not_permitted`
  on direct access. The channels folder never appears in the shared region, under
  any policy.
- **The ACL is matched on the scope map.** Entries are compared placeholder by
  placeholder against the caller's raw scope parameters. Write access requires read access.
- **No existence leak.** A scope that cannot read a channel gets
  `path_not_permitted` for every path in it, reads and writes alike, so it cannot
  tell a configured channel from a missing folder.
- **Policy is a ceiling.** `readonly` removes every channel write. The other
  policies defer to the ACL; `scoped` still denies the shared region.
- **No aliasing.** Channel paths are compared case-insensitively at startup and at
  lookup, so a case-folding filesystem cannot reach a channel under another
  spelling. A resolved path must land in the same channel (or outside all channels)
  after symlinks are followed, so a link inside one channel or in the shared region
  cannot reach into another channel.

## Visibility filters

To avoid surfacing editor/VCS noise and to keep agents from trampling tool state,
two filters apply to listing **and** to direct read/write/edit/delete:

- **Hidden filter** — any path segment beginning with `.` is excluded by default.
  The configured agents folder is exempt even if it begins with `.` (e.g.
  `MUNINN_AGENTS_DIR=.agents` stays traversable). Toggle off with
  `MUNINN_INCLUDE_HIDDEN=true`.
- **Ignore-file filter** — `.gitignore` and `.obsidianignore` patterns are honoured
  hierarchically (the same machinery `ripgrep` uses). Toggle off with
  `MUNINN_HONOR_IGNORE_FILES=false`.

Direct addressing of an excluded path returns `path_not_permitted` — **not**
`not_found` — so the filter does not leak whether the file actually exists.

### Widening visibility

Set `MUNINN_INCLUDE_HIDDEN=true` and/or `MUNINN_HONOR_IGNORE_FILES=false` when
an operator genuinely wants the agent to see hidden or ignored files. Both default
to the conservative setting.

## Recall index isolation

Content recall (`recall_memory_notes`) is backed by **per-scope in-memory indexes,
one index per channel, plus one shared-region index** — never a single combined
index. A query opens a channel's index only when the caller's ACL can read it. A scope's notes
live only in that scope's index, and a query opens **only** the caller's own-scope
index plus (when the policy permits reading the shared region) the shared index.
Cross-scope recall is therefore **structurally impossible**, not merely filtered:
there is no index that holds two scopes' content, so no filter bug can leak one
scope's notes — paths, snippets, or scores — into another's results.

Indexes are seeded from the same visibility walk as `list_memory_notes`, so hidden
and `.gitignore`/`.obsidianignore`-excluded notes never enter any index and can
never surface as a recall hit. The index is held entirely in memory; nothing is
written to disk, so it never appears in the vault, in git, or in a listing.

Snippets use the same virtual link targets as the read path.

## Error hygiene

Internal errors are mapped at the MCP boundary into a human-readable message plus
a structured `code`. Messages reference the **virtual** path the client supplied,
never the resolved physical path, and raw OS error strings are never propagated —
IO failures carry only an error kind and a static context label.

## Deferred to follow-up changes

- **Hot reload of the tokens file** (rotation currently requires a restart).
- **CORS / auth presets** for non-loopback HTTP deployments.
