## MODIFIED Requirements

### Requirement: Structural per-scope index isolation
Recall SHALL be backed by per-scope indexes, one index per configured channel, plus a single shared-region index that excludes the channels folder. A recall query SHALL open only the caller's own-scope index, the index of each channel the caller can read, and, when the active policy permits reading the shared region, the shared index. A scope's content SHALL reside only in that scope's index and a channel's content only in that channel's index, so a recall can never return a hit, path, or snippet belonging to another scope or to a channel the caller cannot read — isolation is structural, not a query-time filter.

#### Scenario: Other scopes' notes are unreachable
- **WHEN** the tool is invoked for scope `{agent:"jarvis", user:"tony"}` and the vault
  also contains matching notes for `jarvis.sam`
- **THEN** no `jarvis.sam` hit, path, or snippet appears in the response, because the
  query never opens `jarvis.sam`'s index

#### Scenario: scoped policy omits the shared index
- **WHEN** the tool is invoked under policy `scoped`
- **THEN** the query opens only the caller's own-scope index and its readable channels' indexes, and returns no hits from the shared region

#### Scenario: Unreadable channels are never opened
- **WHEN** the vault holds matching notes in `Channels/ops` and the caller cannot read `Channels/ops`
- **THEN** no `Channels/ops` hit, path, or snippet appears, because the query never opens that channel's index

#### Scenario: Ignored and hidden notes never match
- **WHEN** a note is excluded by hidden filtering or by an active
  `.gitignore`/`.obsidianignore`/`.ignore` rule
- **THEN** that note is absent from every index and can never appear as a recall hit
