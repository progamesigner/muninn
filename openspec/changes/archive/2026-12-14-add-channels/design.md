# Design

## Context

Muninn classified every path as inside the agents folder (scoped, suffixed) or outside it (shared, unsuffixed), and one server-wide policy governed both. Agents serving different scopes had no area that only some of them could read or write. The design was settled in the Odin vault note `projects/Odin/Muninn/channels-design` (2026-12-12).

## Goals / Non-Goals

Let named scopes share folders with asymmetric read and write access, keep every existing isolation guarantee (recall, backlinks, links, existence of other scopes), and keep the feature inert unless configured. This does not add per-note ACLs, runtime reload of the channels file, channel-scoped core files or diaries, or a channel management tool.

## Decisions

- A separate channels file, in the style of `MUNINN_HTTP_TOKENS_FILE`, keeps ACLs orthogonal to authentication: a token decides which scopes a caller may claim, the channel ACL decides what a scope may touch. Both apply.
- The reserved folder is denied by default even with no channels file, so a folder created before its ACL is never exposed through the shared region.
- The ACL is evaluated on the scope map (placeholder to value), never on the rendered scope string, which can be ambiguous when a value contains the scheme's separator. Every entry must name every placeholder; values are exact strings or `*`. Write access requires read access.
- A scope that cannot read a channel gets `path_not_permitted` for every path in it, writes included, so it cannot tell a configured channel from a missing folder. A reader without write access gets `write_denied`.
- The policy is a ceiling on channels: `readonly` removes every channel write; the other policies defer to the ACL and do not apply their outside-region rule to channels, so `scoped` can open a channel without opening the shared region.
- Channel paths are compared case-insensitively at startup and at lookup, and a resolved path must land in the same channel class after symlinks are followed. This blocks aliasing on case-folding filesystems and symlinks from one channel or the shared region into another channel.
- Each channel has its own recall index, identified on disk by its path because a channel id is only stable within one process. A query opens only the channels the caller can read, so isolation stays structural.
- Links follow a partial order on reader sets: private may link to private, readable channels and shared; a channel may link to itself and shared; shared may link only to shared. The same check guards rename retargeting.
- Backlink indexes are keyed by rendered scope and record the region set they were built over. A query with a different set rebuilds. Snapshots record region names (a channel by path) so a restart reuses a snapshot whose regions all still exist and whose policy part matches, instead of rereading the scope.
- The default layout lists the caller's readable channels with their mode. Core files, the diary, the heartbeat and session context stay inside the agents folder.

## Risks / Trade-offs

- The ACL file is read once at startup; changing it needs a restart, like the tokens file.
- Notes in other scopes that link to a channel note are not visible to the renaming caller, so a rename cannot rewrite them; those links dangle, as they already do for shared notes.
- Several agents writing one channel note can overwrite each other unless they pass `expected_version`. The layout tells agents to do so.

## Migration Plan

No vault migration is needed. Without `MUNINN_CHANNELS_FILE` the only visible change is that `Channels/` (or the configured folder) leaves the shared region. Persisted recall and backlink indexes rebuild once after upgrade.
