## ADDED Requirements

### Requirement: Scope values stay one path segment
The system SHALL reject, with code `invalid_argument`, any scope value that contains `/`, `\` or NUL, or that is `.` or `..`, before it resolves any path or renders any session context. The error SHALL name the key and never echo the value. Dots inside a longer value SHALL remain allowed.

#### Scenario: Traversal through a scope value
- **WHEN** the agents folder is the vault root and a tool is called with `user` set to `q/../../friday.pepper/notes`
- **THEN** the call fails with `invalid_argument` and nothing is written

#### Scenario: Dotted value
- **WHEN** a tool is called with `agent` set to `j.r`
- **THEN** the value is accepted
