# Verification

## Requirement evidence

- Link resolution: `tests/channels.rs` `a_link_resolves_to_a_target_its_note_may_link_to`; backlink fixture tests in `src/backlink.rs` (`build_matches_scan_on_fixture_vault`, `membership_shift_repoints_existing_links`, `external_membership_change_shifts_resolution_on_reconcile`).
- Prefix spelling: `src/path.rs` `prefix_filter_keeps_channel_prefixes_at_the_vault_root`.
- Cleanup: `tests/channels.rs` `removing_the_last_note_keeps_the_channel_folder`.
- Watcher events: `src/recall/mod.rs` and `src/backlink.rs` `a_watcher_event_is_not_consumed_by_another_scopes_query`.
- Hidden segments: `src/channels.rs` `config_validation_rejects_bad_layouts`.
- Rename rule: `tests/channels.rs` `rename_needs_write_access_to_every_channel_referrer`.

## Checks

`cargo fmt --check`; `cargo clippy --all-targets -D warnings` with all, default and no default features; `cargo test` with all and default features.
