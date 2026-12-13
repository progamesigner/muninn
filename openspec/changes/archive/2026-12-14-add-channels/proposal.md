# Proposal

## Why

Agents that serve different scopes need a place to hand work to each other: one agent writes a plan, another reads it. Today the only options are switching bearer tokens, which most MCP clients cannot do per call, or sharing a fake scope through a multi-scope token grant. A shared scope breaks `recall_memory_notes` and `list_memory_notes`, needs invented `<agent>.<user>` names, cannot express "A writes, B reads", and stops a private note from linking to the shared one.

## What Changes

- Add channels: folders under `MUNINN_CHANNELS_DIR` (default `Channels`) declared in `MUNINN_CHANNELS_FILE`, each with read and write lists of scope matchers aligned with `MUNINN_VFS_SCHEME` and supporting `*`.
- Treat the channels folder as a third region next to the agents folder and the shared region. Channel notes carry no scope suffix. Anything under the folder that no channel covers is denied.
- Match the ACL against the caller's scope map, independent of HTTP token grants, so it works under `stdio` too. `readonly` removes channel writes; the other policies defer to the ACL.
- Give each channel its own recall index, opened only for callers that can read it, and restrict backlinks to what each reader can see.
- Replace the shared-to-scoped link guard with a reader-set partial order covering channels.
- List the caller's channels in the default memory layout through a new `{{channels}}` placeholder.

## Capabilities

### New Capabilities

- `channels`: Cross-agent shared folders with per-scope read and write ACLs.

### Modified Capabilities

- `vault-storage`: region detection gains the channel and unconfigured-channel classes.
- `wikilink-references`: the link leak guard becomes a reader-set partial order.
- `recall-search`: index isolation adds one index per channel.

## Impact

Changes configuration, path resolution, policy gating, storage listing, recall and backlink engines, the wikilink transform, the default layout, and documentation. The backlink snapshot format version is bumped and the recall index fingerprint includes the channel set, so persisted indexes rebuild once after upgrade. No vault migration, release, or deployment is included.
