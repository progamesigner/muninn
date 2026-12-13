# Verification

## Coverage

| Dimension | Evidence |
| --- | --- |
| Completeness | 10/10 tasks complete; every requirement of the new `channels` capability and the three modified requirements is implemented and tested. |
| Correctness | Configuration validation, region classification, ACL matching on the scope map, error codes that hide unreadable channels, policy ceiling, case and symlink aliasing, listing, recall isolation, link order, rename retargeting, per-reader backlinks, snapshot reuse and the layout section are covered. |
| Coherence | Channels reuse the existing region gate, unsuffixed shared-region resolution, recall and backlink engines, CAS writes, and template rendering. Without a channels file the only change is that the channels folder leaves the shared region. |

## Requirement evidence

- Channels configuration: `src/channels.rs` `config_validation_rejects_bad_layouts` and `dir_may_not_overlap_the_agents_folder`; `src/config.rs` `channels_dir_is_reserved_by_default_even_without_a_file`, `channels_file_is_read_and_validated`, `channels_need_an_agents_folder_below_the_vault_root`.
- Channel region and default deny: `classify_denies_unconfigured_paths_under_the_dir`, `channel_paths_resolve_unsuffixed_and_unconfigured_ones_are_denied`, `tests/channels.rs` `unconfigured_channel_space_is_denied_and_hidden`.
- Per-scope access: `acl_uses_the_scope_map_with_exact_and_wildcard_matchers`, `write_without_read_grants_nothing`, `tests/channels.rs` `acl_gates_reads_and_writes_per_scope`.
- Policy ceiling: `readonly_policy_suppresses_channel_writes`, `scoped_policy_still_opens_granted_channels_but_not_the_shared_region`.
- No aliasing: `a_symlink_into_another_channel_is_rejected` and the case-variant assertions in `classify_denies_unconfigured_paths_under_the_dir`.
- Listing and filtering: `prefix_filter_keeps_channel_prefixes_at_the_vault_root`, `listing_shows_only_readable_channels_and_takes_a_channel_prefix`.
- Recall isolation: `recall_searches_only_readable_channels`, `recall_sees_a_channel_write_right_away`.
- Backlinks per reader: `backlinks_into_a_channel_note_respect_each_readers_view`, `restart_reuses_a_snapshot_that_includes_channels`.
- Link order: `reader_set_order`, `links_may_only_widen_the_reader_set`, `rename_keeps_channel_links_inside_the_reader_order`.
- Layout: `layout_lists_the_callers_channels`.

## Checks

`cargo fmt --check`; `cargo clippy --all-targets -D warnings` with all, default and no default features; `cargo test` with all and default features. All passed. With `--no-default-features` the HTTP transport tests fail because that build has no HTTP transport; this predates the change.
