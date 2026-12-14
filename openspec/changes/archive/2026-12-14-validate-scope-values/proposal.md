# Proposal

## Why

Scope values become part of a folder and file name, but nothing stopped a value from holding `/`, `\`, `..` or NUL. With channels enabled, the channel-space check refuses such paths, but with the vault root as the agents folder only the vault bound applied, so a caller allowed any `user` (a `*` grant, stdio or the static bearer) could name `q/../../other.scope/notes` and write into another scope's folder.

## What Changes

- Rendering the scheme rejects any scope value that contains `/`, `\` or NUL, or is `.` or `..`, with `invalid_argument`. Dots inside a value stay allowed.

## Capabilities

### New Capabilities

None.

### Modified Capabilities

- `vault-storage`: scope values must stay one path segment.

## Impact

`src/scheme.rs` (`Scheme::render`), which every tool call and session-context render goes through. Clients that used such values were already outside the documented model.
