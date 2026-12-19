# channels Specification

## Purpose
Lets agents that serve different scopes share folders, with per-scope read and write
access, without weakening the isolation of each scope's private notes.

## Requirements

### Requirement: Channels configuration
The system SHALL place all channels under `MUNINN_AGENTS_DIR` (default `Agents`). Each scope has one private channel, addressed as `Agents/@/`. At startup the system SHALL read the optional `MUNINN_CHANNELS_FILE` to configure shared channels. Its JSON object SHALL contain a `channels` array. Each channel declares a vault-relative `path` and optional `read` and `write` arrays. Every grant SHALL name exactly the active scheme's placeholders. Each value SHALL be a non-empty exact string or `*`.

Startup SHALL fail for unreadable or invalid configuration. Each shared channel SHALL be a direct child of the agents folder. The system SHALL reject absolute paths, traversal, hidden segments, names beginning with `@`, and duplicate paths regardless of case. Grant errors SHALL identify the channel without echoing scope values.

#### Scenario: Valid channels file
- **WHEN** `MUNINN_CHANNELS_FILE` declares `Agents/team` with exact and `*` matchers
- **THEN** the server starts and `--print-config` lists `channels = Agents/team`

#### Scenario: Nested channel
- **WHEN** the file declares `Agents/team/sub`
- **THEN** startup fails because the channel is not a direct child

#### Scenario: Reserved private name
- **WHEN** the file declares `Agents/@jarvis.tony` as a shared channel
- **THEN** startup fails

#### Scenario: Folder reserved without a file
- **WHEN** `MUNINN_CHANNELS_FILE` is unset
- **THEN** the caller can use its private channel and no shared channels are configured

#### Scenario: Hidden channel folder
- **WHEN** a channel path is `Agents/.team`
- **THEN** startup fails

### Requirement: Channel region and default deny
The system SHALL resolve a shared note to the same ID-bearing file for every authorised reader. It SHALL exclude unconfigured paths under the agents folder from listings and indexes and return `path_not_permitted` for direct access under every policy.

#### Scenario: Unconfigured folder
- **WHEN** a file exists at `Agents/loose/draft.<id>.md` and no channel covers `Agents/loose`
- **THEN** listings omit it and a read or write returns `path_not_permitted`

#### Scenario: Shared note identity
- **WHEN** a permitted scope writes `Agents/team/plan.md`
- **THEN** the file is stored at `<root>/Agents/team/plan.<id>.md` and other readers read the same file

### Requirement: Per-scope channel access
The system SHALL grant read access to a channel when any `read` entry matches the caller's scope map, comparing each placeholder against its value, and write access only when the caller also has read access and any `write` entry matches. The rendered scope string SHALL NOT be used for matching. A caller without read access SHALL receive `path_not_permitted` for reads and writes of any path in the channel. A caller with read but not write access SHALL receive `write_denied` for writes. Channel access SHALL apply under both transports and in addition to any HTTP token grant.

#### Scenario: Asymmetric access
- **WHEN** `Agents/team` lets `jarvis.tony` read and write and `friday.pepper` read
- **THEN** `friday.pepper` reads a note `jarvis.tony` wrote, and its write returns `write_denied`

#### Scenario: Unlisted scope
- **WHEN** a scope matches no entry of `Agents/team`
- **THEN** reads and writes in `Agents/team` return `path_not_permitted`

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
The system SHALL classify paths case-insensitively against the agents folder, treating a case variant of a configured channel path as unconfigured channel space. A resolved path SHALL be rejected with `path_escapes_root` when, after following symlinks, it lands in a different channel class than the path names, including a symlink inside one channel or in the shared region that points into another channel.

#### Scenario: Symlink into another channel
- **WHEN** `Agents/a/link` is a symlink to `Agents/b`
- **THEN** resolving `Agents/a/link/secret.md` is rejected with `path_escapes_root`

### Requirement: Channel listing and filtering
`list_memory_notes` SHALL include the caller's private notes and the shared channels it can read. An exact agents folder prefix SHALL select vault-relative paths. Other prefixes SHALL resolve relative to the private channel.

#### Scenario: Prefix on a channel
- **WHEN** a reader of `Agents/ops` and `Agents/team` lists with `path_prefix` set to `Agents/team`
- **THEN** the result includes only notes in `Agents/team`

#### Scenario: Case variant is the caller's own folder
- **WHEN** the agents folder is `Agents` and a caller lists with `path_prefix` set to `agents`
- **THEN** the filter is `Agents/@/agents`

### Requirement: Channel recall isolation
The system SHALL keep one recall index per configured channel, holding only that channel's notes with virtual link targets, and SHALL open a channel's index for a query only when the caller can read the channel. A server write to a channel note SHALL be visible to the next recall by any reader.

#### Scenario: Unreadable channel never matches
- **WHEN** `Agents/ops` holds a matching note and the caller cannot read `Agents/ops`
- **THEN** no hit, path or snippet from `Agents/ops` appears

### Requirement: Backlinks per reader
Backlinks of a note SHALL be computed over the caller's visible regions: its own scope, the shared region when the policy allows it, and the channels it can read. A reader SHALL never receive a referrer from another scope's private notes. A restart SHALL reuse a persisted backlink snapshot whose recorded region set still exists and matches the policy, without rereading unchanged notes.

#### Scenario: Private referrer stays private
- **WHEN** `jarvis.tony` links its private note to `Agents/team/plan` and `friday.pepper` reads `Agents/team/plan.md` with backlinks
- **THEN** `friday.pepper` cannot see the private referrer from `jarvis.tony`

### Requirement: Channels in the memory layout
The layout render SHALL provide a `{{channels}}` placeholder that expands to a `## Channels` section listing each channel the scope can read as its path with `read/write` or `read-only`, where `read-only` applies when the ACL or the policy forbids writes, and to an empty string when the scope can read none. The compiled-in default layout SHALL include the placeholder. Channels SHALL NOT affect the foundational files, the diary, the heartbeat, or the session-context render.

#### Scenario: Reader-only scope
- **WHEN** a scope can read but not write `Agents/team` and renders the default layout
- **THEN** the layout contains ``- `Agents/team/` (read-only)``

### Requirement: Channel folders survive cleanup
Empty-folder cleanup after a delete or rename SHALL stop at the agents folder and at every private or shared channel root, removing only empty folders inside a channel.

#### Scenario: Last note removed
- **WHEN** a caller deletes the only note under `Agents/team/sub/`
- **THEN** `Agents/team/sub` is removed and `Agents/team` remains

### Requirement: Rename needs write access to channel referrers
A rename SHALL rewrite every referrer the caller can see. When a referrer lives in a channel the caller can read but not write, the rename SHALL be refused with `write_denied` and nothing SHALL change, so a rename never leaves a broken link in a channel its author cannot repair.

#### Scenario: Read-only referrer blocks the rename
- **WHEN** a channel note links to `Notes/spec.md` and a caller that can only read the channel renames `Notes/spec.md`
- **THEN** the rename returns `write_denied` and `Notes/spec.md` is unchanged, while a caller with write access to the channel can rename it
