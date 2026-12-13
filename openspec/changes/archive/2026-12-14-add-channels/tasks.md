# Tasks

## 1. Configuration and regions

- [x] 1.1 Parse and validate `MUNINN_CHANNELS_DIR` and `MUNINN_CHANNELS_FILE`; verify layout, traversal, overlap, unknown-key, wildcard and unreadable-file errors.
- [x] 1.2 Add the channel and unconfigured-channel regions, unsuffixed resolution, case-insensitive classification and the symlink check; verify resolver tests.

## 2. Access control

- [x] 2.1 Resolve channel access per request from the scope map and gate every read and write; verify ACL, hidden-channel, readonly and scoped integration tests.
- [x] 2.2 List readable channels and accept channel paths in `path_prefix`; verify listing tests.

## 3. Indexes and links

- [x] 3.1 Add one recall index per channel and open only readable ones; verify isolation and own-write tests.
- [x] 3.2 Build backlink indexes over each caller's region set and reuse snapshots across restarts; verify reader-view and restart tests.
- [x] 3.3 Replace the link leak guard with the reader-set order for writes and rename retargeting; verify link and rename tests.

## 4. Documentation and completion

- [x] 4.1 Add the `{{channels}}` layout section and document channels in the README and security notes.
- [x] 4.2 Run format, lint on all feature sets, and tests; sign commits and push only the `channels` branch.
