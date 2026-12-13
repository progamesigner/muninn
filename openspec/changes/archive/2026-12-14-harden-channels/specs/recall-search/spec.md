## ADDED Requirements

### Requirement: Watcher events reach every index
Every recall index (per scope, per channel, and shared) SHALL reconcile on its next use after a filesystem watcher event, regardless of which caller's query runs first. A query SHALL NOT consume the signal for indexes it does not open.

#### Scenario: Another caller queries first
- **WHEN** a human edits a note of `Channels/ops`, the watcher fires, and a caller that cannot read `Channels/ops` runs recall first
- **THEN** the next recall by a reader of `Channels/ops` reflects the edit, within the freshness window
