# Search and index storage

Use `list_memory_notes` when you know a folder. Use `recall_memory_notes` to
find text, filter properties or answer questions about recent changes.
For backlinks to one known path, call `read_memory_note` with `backlinks: true`.

## Recall

The server builds indexes at startup. Its own writes update search immediately.
After an external edit, the filesystem watcher signals a refresh. Periodic
metadata checks catch missed events. A direct read can see an edit before search.

A query searches the caller's private index, readable shared channels and,
if policy permits, notes outside the managed folder. Use `path_prefix` to
narrow the query. Scores are relative to each index, so a top hit from a
small channel can rank alongside one from a much larger collection.

Two backends, selected by `MUNINN_RECALL_BACKEND`:

- **`simple`** (default) — case-insensitive substring `query` and `regex`. No ranking beyond match count; frontmatter property `filters` return `unsupported`.
- **`tantivy`** — BM25-ranked full-text, snippet generation, and frontmatter property `filters` (`eq`, `contains`, `exists`, numeric/lexical comparisons). Requires building with the feature; otherwise the server logs a fallback to `simple`:

  ```sh
  cargo build --release --features recall-tantivy
  ```

Tantivy indexes each Han character separately in note bodies and paths.
For example, `檔案上限` finds `確認檔案上限是多少` because the characters
occur in order at consecutive token positions. Spaces and punctuation can
separate those tokens. For an exact substring, leave `query` null and pass
the literal text in `regex`, escaping any regex metacharacters.

Scores range from 0 to 1 within each index. A regex-only query reports
truncation if it reaches the [scan limit](configuration.md#search).
Wait for [readiness](deployment.md#container-image) after startup.

## Find recent changes

Each hit includes `modified_at` in UTC. The interval includes `modified_after`
and excludes `modified_before`. Use RFC 3339 timestamps or dates at midnight
in `MUNINN_TIMEZONE`. For example, use `2026-03-01` and `2026-04-01` to find
notes modified in March. File restores and sync tools can preserve old times.

With only time bounds, both backends read the index manifest and return
newest first with score 1 and empty snippets. Add a content condition to
rank matching notes by score within that interval.

## Persistent recall index

Set `MUNINN_RECALL_INDEX_DIR` with the Tantivy backend to keep indexes across restarts.
At startup Muninn checks each indexed file against the vault. The first startup
after this format change rebuilds both recall and backlink indexes.

Standalone recall and backlinks check for external edits when they reconcile.
On Unix they compare the device, inode and status change time (`ctime`) as well
as file size and modification time. This catches replacements and rewrites
that preserve size and modification time. Search results and date filters
still use the file’s modification time.

Muninn also checks content for very recent or millisecond-aligned change
times, and on systems without Unix metadata. This can require reading
unchanged files during a scan. A filesystem that reports stale metadata or
reuses an older, fine-grained change time can still hide edits. If a sync
tool leaves results stale, update the file’s modification time and let
Muninn reconcile again.

Unset is the default and behaves exactly as before: memory only, nothing written to disk. Rolling back is just unsetting the variable — nothing on disk is needed to start in memory-only mode, and a leftover index directory is inert.

The layout is `<index_dir>/<fingerprint>/<region>/`, where the fingerprint covers the index format version plus the configuration that shapes what gets ingested (`MUNINN_VFS_SCHEME`, `MUNINN_AGENTS_DIR`, and the visibility settings). Change any of those, or upgrade to a server with a newer index format, and the old fingerprint directory is deleted and the index rebuilt — a persisted index is never read under a configuration it was not built for. The same fallback covers damage: an index that cannot be opened, or whose schema does not match, is wiped and rebuilt with a `WARN`. The process does not exit, and it never serves results from a foreign or half-read index.

If Tantivy cannot commit an update or reload its reader, the standalone server logs a warning and `GET /readyz` returns `503`. Queries that need the affected region retry the update, including queries with only time bounds. If the retry fails, the query returns an `io` error. Queries that use only healthy regions still work.

If two managed files claim the same virtual path, recovery removes the old
search result. Resolve the duplicate in the vault so Muninn can index the
remaining file on its next scan.

Check the index volume for free space and file size limits. The server waits five seconds between background retry attempts, even without traffic. It reads the last committed metadata and checks the Markdown files for changes. Once every region has recovered, readiness returns to `200` without a restart or a note edit.

The server keeps failed scopes in memory for recovery, so the number of resident scopes can temporarily exceed `MUNINN_RECALL_MAX_RESIDENT_SCOPES`.

Operational constraints:

- **One writer per directory.** tantivy takes a writer lock per index, so two server processes must not share one index directory. Give each replica its own.
- **Absolute, and outside the vault root.** The vault watcher watches the root recursively; index writes inside it would mark the engine dirty on every commit. A path inside the vault fails startup with a message naming both variables.
- **Disk sizing.** Budget roughly the size of the vault's indexable text, plus headroom for segment merges — 2–3× the text size is a safe starting point for a volume. Stale fingerprint directories are pruned at startup, so disk use does not accumulate across upgrades or configuration changes.

In Kubernetes an `emptyDir` is usually the right volume: it survives the container restarts a liveness kill causes (the case where a slow cold build hurts most) and is discarded when the pod is rescheduled, which pays one full rebuild — correct by construction, since a fresh pod may land on a different node.

```yaml
volumes:
  - name: recall-index
    emptyDir:
      sizeLimit: 2Gi
containers:
  - name: muninn
    env:
      - { name: MUNINN_RECALL_BACKEND, value: tantivy }
      - { name: MUNINN_RECALL_INDEX_DIR, value: /var/lib/muninn/index }
    volumeMounts:
      - { name: recall-index, mountPath: /var/lib/muninn/index }
```

Watch the `recall index ready` log line's `elapsed` field to see the payoff: the second start over an unchanged vault should reach ready in a fraction of the cold build's time.
