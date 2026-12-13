# Verification

## Requirement evidence

- Link resolution: `tests/channels.rs` `a_link_resolves_to_a_target_its_note_may_link_to`; backlink fixture tests in `src/backlink.rs` (`build_matches_scan_on_fixture_vault`, `membership_shift_repoints_existing_links`, `external_membership_change_shifts_resolution_on_reconcile`).
- Prefix spelling: `src/path.rs` `prefix_filter_keeps_channel_prefixes_at_the_vault_root`.
- Cleanup: `tests/channels.rs` `removing_the_last_note_keeps_the_channel_folder`.
- Watcher events: `src/recall/mod.rs` and `src/backlink.rs` `a_watcher_event_is_not_consumed_by_another_scopes_query`.
- Hidden segments: `src/channels.rs` `config_validation_rejects_bad_layouts`.
- Rename rule: `tests/channels.rs` `rename_needs_write_access_to_every_channel_referrer`.

## Second review

A second `/code-review high` over the fix commits found two regressions, both fixed:

- Persisted backlink snapshots held edges resolved by the old rule; `SNAPSHOT_VERSION` is now 3, so they rebuild once.
- A note moved out of its scope resolved its own self-links from the destination region; rename now resolves them where they were authored and checks the leak guard at the destination. `tests/channels.rs` `a_moved_note_keeps_its_link_to_itself`.

## End-to-end run

A release build (`--all-features`) served a disposable vault over the HTTP transport with scoped bearer tokens, two channels, a stray unconfigured folder, the tantivy backend and `MUNINN_RECALL_INDEX_DIR`. 42 checks passed: ACL reads, writes and listings, unconfigured space, recall isolation, watcher freshness, link order, per-reader backlinks, rename, cleanup, the layout's channel list, token versus ACL, restarts with an offline edit, and the `readonly` and `scoped` policies.

It found one log problem: a backlink snapshot saved under another region set (a policy or ACL change) or an older format was rebuilt with a "corrupt" `WARN`. It now rebuilds with an `INFO` line, and only an unreadable snapshot warns. `tests/recall_index_dir_warnings.rs` covers it.

## Checks

`cargo fmt --check`; `cargo clippy --all-targets -D warnings` with all, default and no default features; `cargo test` with all and default features.
