## MODIFIED Requirements

### Requirement: Visible-set link resolution

The system SHALL resolve a `[[wikilink]]` target against the caller's visible set
— the union of the caller's own scope (inside the agents folder, suffix stripped),
the channels the caller can read, and the shared region (outside the agents
folder) — using Obsidian's basename matching. The system SHALL NOT resolve a target
to any file outside the caller's visible set. When several visible notes match,
the system SHALL prefer the notes the linking note may link to under the reader-set
order (see *Cross-scope link leak prevention*), then the caller's own scope, then
channels, then the shared region, then the smallest clean path. When only notes the
linking note may not link to match, the best of them SHALL be selected so the leak
guard can refuse it.

#### Scenario: Bare name resolves to a unique visible note
- **WHEN** scope is `{agent:"jarvis", user:"tony"}`, the caller's own scope
  contains `topics/rust.md`, and the caller writes a note containing `[[rust]]`
- **THEN** the link resolves to `topics/rust.md` in the caller's own scope

#### Scenario: Target in another scope does not resolve
- **WHEN** the only note with basename `rust` on disk belongs to scope
  `{agent:"jarvis", user:"sam"}` and the caller `{agent:"jarvis", user:"tony"}`
  writes `[[rust]]`
- **THEN** the target does not resolve (it is outside the caller's visible set)
  and the link is treated as dangling and left verbatim

#### Scenario: Shared note prefers a shared target
- **WHEN** the caller's own scope and the shared region both hold a note with basename `plan`, and the caller writes `[[plan]]` into a shared note
- **THEN** the link resolves to the shared note and the write succeeds
