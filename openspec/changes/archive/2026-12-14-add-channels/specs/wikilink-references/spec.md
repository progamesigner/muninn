## MODIFIED Requirements

### Requirement: Cross-scope link leak prevention

The system SHALL reject a write whose content contains a link that resolves to a note some readers of the written file cannot read, because persisting it would reveal that note's existence. Reader sets are ordered: a note in the caller's own scope may link to its own scope, to channels the caller can read, and to the shared region; a channel note may link to the same channel and to the shared region; a shared note may link only to the shared region. The error SHALL be `write_denied`, SHALL name the offending target, and the file SHALL be left unchanged. A rename that would retarget an existing link against this order SHALL be refused the same way.

#### Scenario: Shared file linking to a scoped note is rejected
- **WHEN** policy permits writing the shared file `Actions/release.md`, and the
  caller writes content into it containing `[[rust]]` where `rust` resolves only
  into the caller's own scope
- **THEN** the write is refused with a `write_denied`-class error naming `rust`
  and `Actions/release.md` is unchanged

#### Scenario: Shared file linking to a shared note is allowed
- **WHEN** the caller writes `Actions/release.md` containing `[[changelog]]` where
  `changelog` resolves to the shared `Actions/changelog.md`
- **THEN** the write succeeds and the persisted content contains `[[changelog]]`

#### Scenario: Channel note linking to a private note is rejected
- **WHEN** the caller writes `Channels/team/leak.md` containing `[[secret]]` where `secret` resolves into the caller's own scope
- **THEN** the write is refused with `write_denied` naming `secret`

#### Scenario: Channel note linking to another channel is rejected
- **WHEN** a reader of both `Channels/ops` and `Channels/team` writes `Channels/ops/leak.md` containing `[[Channels/team/plan]]`
- **THEN** the write is refused with `write_denied`

#### Scenario: Private note linking to a channel is allowed
- **WHEN** the caller writes a note in its own scope containing `[[Channels/team/plan]]` and can read `Channels/team`
- **THEN** the write succeeds and the stored link carries no scope suffix

#### Scenario: Rename into a private location under a channel referrer is rejected
- **WHEN** `Channels/team/notes.md` links to `Channels/team/draft.md` and the caller renames `Channels/team/draft.md` into its own scope
- **THEN** the rename is refused with `write_denied`
