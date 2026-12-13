## MODIFIED Requirements

### Requirement: Region detection
The system SHALL, for every virtual path that passes vault-root containment, classify it as *inside the agents folder*, *inside a configured channel*, *unconfigured channel space* (under `MUNINN_CHANNELS_DIR` but covered by no channel), or *outside the agents folder but inside the vault root*. The agents folder is determined entirely by `MUNINN_AGENTS_DIR` and the channels folder by `MUNINN_CHANNELS_DIR`; no globs are involved. Channel classification takes precedence and is case-insensitive.

#### Scenario: Path under agents folder
- **WHEN** `MUNINN_AGENTS_DIR=Agents` and virtual path is `Agents/topics/rust.md`
- **THEN** the region is `inside-agents-folder`

#### Scenario: Path outside agents folder
- **WHEN** `MUNINN_AGENTS_DIR=Agents` and virtual path is `Actions/release.md`
- **THEN** the region is `outside-agents-folder`

#### Scenario: Path in a channel
- **WHEN** `Channels/team` is a configured channel and virtual path is `Channels/team/plan.md`
- **THEN** the region is that channel

#### Scenario: Path in unconfigured channel space
- **WHEN** no channel covers `Channels/loose` and virtual path is `Channels/loose/draft.md`
- **THEN** the region is `unconfigured-channel` and the path is never readable or writable

#### Scenario: Vault root is agents folder
- **WHEN** `MUNINN_AGENTS_DIR=.` and virtual path is `anything.md`
- **THEN** the region is `inside-agents-folder`, the `outside-agents-folder` region is empty, and channels are disabled
