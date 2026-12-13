# Proposal

## Why

A review of the channels branch found six defects: link resolution picked targets the leak guard then refused, a `path_prefix` named `channels` in any case was taken for the channels folder, deleting a channel's last note removed the channel folder, a watcher event could be consumed by a query that never opened the stale index, hidden channel folders started fine but were unreachable, and the rename rule for read-only channel referrers was unstated.

## What Changes

- Resolve each link from the linking note's region: targets it may link to rank first, before the own-scope tie-break. Backlinks use the same rule.
- Treat a `path_prefix` as the channels folder only when spelled exactly.
- Stop empty-folder cleanup at the channels folder and each channel.
- Replace the watcher's single dirty flag with a generation counter that each recall and backlink index compares against.
- Reject hidden segments in the channels folder and channel paths at startup.
- State that renaming needs write access to every visible channel referrer.

## Capabilities

### New Capabilities

None.

### Modified Capabilities

- `channels`: configuration, listing, cleanup and rename rules.
- `wikilink-references`: resolution prefers targets the linking note may reach.
- `backlink-index`: referrer resolution follows the same rule; watcher events reach every scope.
- `recall-search`: watcher events reach every index.

## Impact

Changes `src/wikilink.rs`, `src/backlink.rs`, `src/recall/mod.rs`, `src/path.rs`, `src/channels.rs`, tests and docs. A shared note that links a basename present both in a scope and in the shared region now resolves to the shared note for every scope; before, it resolved into the scope. Such links could only be written outside Muninn, since the leak guard refused them.
