## MODIFIED Requirements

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

### Requirement: Channel listing and filtering
`list_memory_notes` SHALL include notes of every channel the caller can read and no others. A `path_prefix` that is the channels folder, spelled exactly, or a path beneath it SHALL be applied as a vault-root path rather than being prefixed with the agents folder. Any other spelling, including a case variant, SHALL be treated as a folder of the caller's own.

#### Scenario: Prefix on a channel
- **WHEN** a reader of `Channels/ops` and `Channels/team` lists with `path_prefix` `Channels`
- **THEN** the result is exactly the notes of those two channels

#### Scenario: Case variant is the caller's own folder
- **WHEN** the channels folder is `Channels` and a caller lists with `path_prefix` `channels`
- **THEN** the filter is `Agents/channels`, the caller's own folder

## ADDED Requirements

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
