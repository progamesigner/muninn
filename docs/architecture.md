# How Muninn handles a note

A user can close every client, move a file in Obsidian and start Muninn again.
The server must still find that note and decide who may read it. That gives
the filesystem three jobs. Markdown holds the content, a filename suffix
identifies a managed note, and its current directory determines access.
Muninn can rebuild the catalog, search indexes and backlink maps from the vault.

## Follow a write

Take the [first note](../README.md#save-your-first-note) as an example.

1. **Accept the request.** [HTTP](../src/transport/http.rs) checks the Host
   header and any bearer credentials. [stdio](../src/transport/stdio.rs)
   trusts the process launching it and reserves stdout for MCP. Both reach
   [the MCP handler](../src/mcp.rs), which dispatches blocking file work to
   Tokio's blocking pool so a slow disk need not stall HTTP probes.
2. **Bind the scope.** With the default [scheme](../src/scheme.rs), the
   arguments `demo` and `alex` select one private channel. A scoped HTTP
   token limits which pairs the caller may claim. Without that check a
   client can change both arguments. See [security](security.md).
3. **Resolve the path.** The [resolver](../src/path.rs) maps `Agents/@/`
   to `Agents/@demo.alex/`. It checks containment and visibility. A request
   for `Agents/team/` instead needs a [channel grant](../src/channels.rs).
   For `Actions/plan.md` outside the managed folder, the default
   [policy](../src/policy.rs) permits reads only.
4. **Check and store the note.** The [tool layer](../src/tools.rs) enforces
   the private root rules and transforms links. [Storage](../src/storage.rs)
   checks the requested precondition under lock. On creation the new file
   is `Agents/@demo.alex/topics/plan.<id>.md`. A second create with
   `expected_absent: true` fails even if the content is identical.
5. **Update derived data.** The server updates [recall](../src/recall/)
   and [backlinks](../src/backlink.rs). On read, the client gets virtual
   paths again. It never needs to compute a filename or store a note ID.

## Why keep both a path and an ID?

A path tells a reader where to find a note today. A link should also survive
a move. [The catalog](../src/notes.rs) maps paths to IDs and back, so a
stored link can follow the same file into a different folder. The cost is
visible in the filename and in the scan of managed filenames on tool calls.
Copying a file with its suffix creates an ambiguous ID. Create copies through
MCP and preserve the suffix only for moves.

An ID grants no access. Suppose a team plan links to a team checklist.
Moving the checklist into a private channel leaves the same ID but changes
its readers. Muninn checks whether everyone who can read the plan can also
read the checklist. If a move breaks that rule, the plan stays readable and
Muninn hides only the link to the checklist. The same rule applies to links
in [frontmatter](../src/frontmatter.rs). See [link syntax](tools.md#cross-note-links).

## What can race?

The catalog lock coordinates filename scans and ID allocation across
cooperating processes. Readers share it and mutations take it exclusively.
[Striped locks](../src/write_locks.rs) bound the number of lock files for
target updates. Unrelated paths can land on the same stripe and wait.
Acquiring stripes in ascending order keeps multi-file operations from
waiting on one another in opposite orders.

A temp file, fsync and rename protect a single replacement. They cannot
prevent two clients from reading the same version and writing different
plans. Pass the version from the read to reject a stale edit. An editor
that ignores the locks can still race a server write.

A batch validates inputs before writing. A rename also plans changes to
referrers and checks their snapshots under lock, and again once the new files
are synced to disk. An edit saved in between refuses the rename. It then moves
a managed note in one atomic step, so a crash leaves a single copy. Referrers
that were not rewritten yet still open it by ID, but they keep the old link
text, which Obsidian cannot follow. Replacing the whole referrer or renaming
the note again refreshes it. Appends, property updates and edits elsewhere in
the referrer do not. Versions up to 1.10.3 could leave two copies with the same
ID. Repeat that rename to finish it. See [deployment](deployment.md#write-locks-and-upgrades)
for the filesystem and shared lock requirements.

## Why two indexes?

[Recall](search.md) answers “Which notes mention Friday?” Separate indexes
let the server skip inaccessible collections before ranking results.
[Backlinks](../src/backlink.rs) answer “Which notes link to this plan?”
The answer depends on the reader. A team member can see a link from their
own private diary that another member cannot see. Keeping a reverse map per
scope costs memory and maintenance on shared writes, but avoids reading
every note body for each lookup or rename.

An external edit bypasses the write path. Watcher events and metadata checks
trigger reconciliation. Adding a target can resolve a previously dangling
link even when the referring file is unchanged. A changed catalog therefore
also invalidates assumptions about link targets. For multiple processes,
share the vault and lock directory, and give each process its own index directory.

## Trace a change

Start with the observable behavior. Run the matching test before and after
the change, then update the linked guide if a user would see a difference.

| Behavior | Implementation | Integration tests under [tests/](../tests/) |
|---|---|---|
| Transports and schema | [MCP](../src/mcp.rs) | `http_transport`, `stdio_transport`, `schema_snapshots`, `liveness_under_build` |
| Paths, permissions and note tools | [Tools](../src/tools.rs) | `tools`, `channels`, `wikilinks` |
| Versions, locks and interrupted writes | [Storage](../src/storage.rs) | `conditional_storage`, `striped_locks`, `crash_safety`, `open_files` |
| Search and backlink startup | [Recall](../src/recall/), [backlinks](../src/backlink.rs) | `recall_eviction`, `recall_build_logs`, `backlink_build_logs` |
| [Session rendering](session-context.md) | [Renderer](../src/session_context.rs), [templates](../src/template.rs) | `session_context` |
| [Vault upgrades](deployment.md#upgrading-from-v170) | [Migration](../src/migration.rs) | `migrate` |

For example, run `cargo test --test channels` to check access rules.
[CI](../.github/workflows/checks.yaml) checks both default and optional features.

```sh
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo clippy --all-targets --all-features -- -D warnings
cargo test
cargo test --all-features
```
