## MODIFIED Requirements

### Requirement: Maintained per-scope reverse link index
The system SHALL maintain, for each rendered scope, a reverse link index mapping
each visible target note (clean virtual path, `.md` stripped) to the set of
visible notes whose links resolve to that target under that scope's visible set,
computed with the same resolution rules as the forward link transform
(the referrer's region decides which targets it may reach, then the own-scope-
preferred tie-break; shortest unambiguous names; all supported link forms;
dangling links count toward nothing). The shared region's notes and the notes of
each channel the scope can read SHALL be indexed once per scope as referrers, with
their links resolved against that scope's visible set.

#### Scenario: Reverse index mirrors forward resolution
- **WHEN** scope `jarvis.tony` owns `Agents/notes/memo.md` linking `[[rust]]`
  that forward-resolves to `Agents/topics/rust.md`
- **THEN** the reverse index for scope `jarvis.tony` maps
  `Agents/topics/rust` to a set containing `Agents/notes/memo`

#### Scenario: Shared referrer is resolved under the caller's scope
- **WHEN** the shared note `Actions/release.md` links `[[topics/rust]]` and
  `[[rust]]`, scope `jarvis.tony` owns `Agents/topics/rust.md`, scope `jarvis.sam`
  does not, and the shared `Lang/rust.md` exists
- **THEN** under scope `jarvis.tony` the reverse index maps `Agents/topics/rust`
  (the only `topics/rust` candidate) and `Lang/rust` (the shared candidate a shared
  note prefers) to sets containing `Actions/release`, while under scope `jarvis.sam`
  `[[topics/rust]]` dangles and `[[rust]]` maps `Lang/rust`

#### Scenario: Dangling links produce no entry
- **WHEN** a visible note links `[[ghost]]` and no visible note resolves that target
- **THEN** the reverse index contains no entry pointing at any `ghost` target
  contributed by that note

### Requirement: Reverse index reconciles external edits
The system SHALL update the reverse index from external edits via the
filesystem watcher (debounced and ignore-filtered) and the periodic stat-diff
reconcile as a backstop, so backlink queries reflect Obsidian or human edits
within the reconcile window. A watcher event SHALL reach every scope's index: a
query from one scope SHALL NOT consume the signal another scope's index still
needs.

#### Scenario: An external edit is picked up
- **WHEN** a human adds a link to T in a note via Obsidian while the server runs
- **THEN** after the watcher reconcile a backlink query for T includes that note

#### Scenario: Another scope queries first
- **WHEN** a note of scope `jarvis.sam` gains a link through an external edit, the watcher fires, and scope `jarvis.tony` queries before `jarvis.sam`
- **THEN** the next backlink query by `jarvis.sam` includes the new referrer
