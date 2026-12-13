# channels Specification

## Purpose
Lets agents that serve different scopes share folders, with per-scope read and write
access, without weakening the isolation of each scope's private notes.

## Requirements

### Requirement: Channels configuration
The system SHALL read `MUNINN_CHANNELS_DIR` (default `Channels`), a folder relative to the vault root, and `MUNINN_CHANNELS_FILE`, an optional JSON file of the form `{ "channels": [ { "path": …, "read": [ … ], "write": [ … ] } ] }`, once at startup. Each `read` and `write` entry SHALL name every placeholder of the active scheme and no other key, with each value an exact non-empty string or `*`. Startup SHALL fail when the file cannot be read or parsed, when the folder or a channel path is absolute, contains traversal, or contains a hidden (dot-prefixed) segment, when the folder overlaps the agents folder, when a channel path is not strictly inside the folder or overlaps the agents folder, or when two channel paths are equal or nested (compared case-insensitively). Errors SHALL identify a channel by position and never echo scope values. When the agents folder is the vault root, channels SHALL be disabled and setting `MUNINN_CHANNELS_FILE` SHALL fail startup.

#### Scenario: Valid channels file
- **WHEN** `MUNINN_CHANNELS_FILE` declares `Channels/team` with exact and `*` matchers
- **THEN** the server starts and `--print-config` lists `channels = Channels/team`

#### Scenario: Channel nested in another
- **WHEN** the file declares `Channels/x` and `Channels/X/y`
- **THEN** startup fails naming the overlap with channel 1

#### Scenario: Folder reserved without a file
- **WHEN** `MUNINN_CHANNELS_FILE` is unset
- **THEN** the channels folder is still reserved and every path under it is denied

#### Scenario: Hidden channel folder
- **WHEN** `MUNINN_CHANNELS_DIR` is `.shared` or a channel path is `Channels/.team`
- **THEN** startup fails, because hidden segments are filtered out of every listing and read

### Requirement: Channel region and default deny
The system SHALL classify a path under the channels folder as belonging to the configured channel whose path prefixes it, or as unconfigured channel space when none does. A channel note SHALL resolve to the same physical file for every scope, with no scope suffix. Unconfigured channel space SHALL be hidden from every listing and index and SHALL answer `path_not_permitted` to reads and writes under every policy. The channels folder SHALL never be part of the shared region.

#### Scenario: Unconfigured folder
- **WHEN** a file exists at `Channels/loose/draft.md` and no channel covers `Channels/loose`
- **THEN** listings omit it and a read or write returns `path_not_permitted`

#### Scenario: Unsuffixed storage
- **WHEN** a permitted scope writes `Channels/team/plan.md`
- **THEN** the file is stored at `<root>/Channels/team/plan.md` and other readers read the same file

### Requirement: Per-scope channel access
The system SHALL grant read access to a channel when any `read` entry matches the caller's scope map, comparing each placeholder against its value, and write access only when the caller also has read access and any `write` entry matches. The rendered scope string SHALL NOT be used for matching. A caller without read access SHALL receive `path_not_permitted` for reads and writes of any path in the channel. A caller with read but not write access SHALL receive `write_denied` for writes. Channel access SHALL apply under both transports and in addition to any HTTP token grant.

#### Scenario: Asymmetric access
- **WHEN** `Channels/team` lets `jarvis.tony` read and write and `friday.pepper` read
- **THEN** `friday.pepper` reads a note `jarvis.tony` wrote, and its write returns `write_denied`

#### Scenario: Unlisted scope
- **WHEN** a scope matches no entry of `Channels/team`
- **THEN** reads and writes in `Channels/team` return `path_not_permitted`

#### Scenario: Write without read
- **WHEN** a scope matches only a `write` entry
- **THEN** it has no access to the channel

### Requirement: Policy ceiling on channels
The system SHALL apply `MUNINN_POLICY` to channels only as a ceiling: under `readonly` every channel write SHALL return `write_denied`; under `scoped`, `namespaced` and `readwrite` channel access SHALL follow the ACL alone. Under `scoped` the shared region SHALL stay denied while granted channels remain accessible.

#### Scenario: readonly
- **WHEN** the policy is `readonly` and a scope with write access writes a channel note
- **THEN** the write returns `write_denied` and reads still succeed

#### Scenario: scoped
- **WHEN** the policy is `scoped`
- **THEN** a granted scope reads and writes its channel while `Actions/release.md` returns `path_not_permitted`

### Requirement: No channel aliasing
The system SHALL classify paths case-insensitively against the channels folder, treating a case variant of a configured channel path as unconfigured channel space. A resolved path SHALL be rejected with `path_escapes_root` when, after following symlinks, it lands in a different channel class than the path names, including a symlink inside one channel or in the shared region that points into another channel.

#### Scenario: Symlink into another channel
- **WHEN** `Channels/a/link` is a symlink to `Channels/b`
- **THEN** resolving `Channels/a/link/secret.md` is rejected with `path_escapes_root`

### Requirement: Channel listing and filtering
`list_memory_notes` SHALL include notes of every channel the caller can read and no others. A `path_prefix` that is the channels folder, spelled exactly, or a path beneath it SHALL be applied as a vault-root path rather than being prefixed with the agents folder. Any other spelling, including a case variant, SHALL be treated as a folder of the caller's own.

#### Scenario: Prefix on a channel
- **WHEN** a reader of `Channels/ops` and `Channels/team` lists with `path_prefix` `Channels`
- **THEN** the result is exactly the notes of those two channels

#### Scenario: Case variant is the caller's own folder
- **WHEN** the channels folder is `Channels` and a caller lists with `path_prefix` `channels`
- **THEN** the filter is `Agents/channels`, the caller's own folder

### Requirement: Channel recall isolation
The system SHALL keep one recall index per configured channel, holding only that channel's notes verbatim, and SHALL open a channel's index for a query only when the caller can read the channel. A server write to a channel note SHALL be visible to the next recall by any reader.

#### Scenario: Unreadable channel never matches
- **WHEN** `Channels/ops` holds a matching note and the caller cannot read `Channels/ops`
- **THEN** no hit, path or snippet from `Channels/ops` appears

### Requirement: Backlinks per reader
Backlinks of a note SHALL be computed over the caller's visible regions: its own scope, the shared region when the policy allows it, and the channels it can read. A reader SHALL never receive a referrer from another scope's private notes. A restart SHALL reuse a persisted backlink snapshot whose recorded region set still exists and matches the policy, without rereading unchanged notes.

#### Scenario: Private referrer stays private
- **WHEN** `jarvis.tony` links its private note to `Channels/team/plan` and `friday.pepper` reads `Channels/team/plan.md` with backlinks
- **THEN** `friday.pepper` sees channel and shared referrers only

### Requirement: Channels in the memory layout
The layout render SHALL provide a `{{channels}}` placeholder that expands to a `## Channels` section listing each channel the scope can read as its path with `read/write` or `read-only`, where `read-only` applies when the ACL or the policy forbids writes, and to an empty string when the scope can read none. The compiled-in default layout SHALL include the placeholder. Channels SHALL NOT affect the foundational files, the diary, the heartbeat, or the session-context render.

#### Scenario: Reader-only scope
- **WHEN** a scope can read but not write `Channels/team` and renders the default layout
- **THEN** the layout contains ``- `Channels/team/` (read-only)``

### Requirement: Channel folders survive cleanup
Empty-folder cleanup after a delete or rename SHALL stop at the channels folder and at every configured channel path, removing only empty folders inside a channel.

#### Scenario: Last note removed
- **WHEN** a caller deletes the only note under `Channels/team/sub/`
- **THEN** `Channels/team/sub` is removed and `Channels/team` remains

### Requirement: Rename needs write access to channel referrers
A rename SHALL rewrite every referrer the caller can see. When a referrer lives in a channel the caller can read but not write, the rename SHALL be refused with `write_denied` and nothing SHALL change, so a rename never leaves a broken link in a channel its author cannot repair.

#### Scenario: Read-only referrer blocks the rename
- **WHEN** a channel note links to `Notes/spec.md` and a caller that can only read the channel renames `Notes/spec.md`
- **THEN** the rename returns `write_denied` and `Notes/spec.md` is unchanged, while a caller with write access to the channel can rename it
