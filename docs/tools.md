# Work with notes

Call `tools/list` on the connected server to get its exact schema. Each call
needs the scope fields from the [VFS scheme](configuration.md#vfs-scheme).
The schema requires every key and rejects unknown keys. For optional values,
send `null` where the schema permits it. Send `[]` for unused recall filters.

Use vault-relative paths returned by the server. For example, write a project
note to `Agents/@/topics/plan.md`. Share it at `Agents/team/plan.md` only if
the [channel rules](configuration.md#channels) grant write access.

## Tools

| Tool | Purpose |
|---|---|
| `list_memory_notes` | Paginated listing of virtual paths visible to the scope (`limit` default 200, max 1000; opaque `cursor`; optional `path_prefix`, relative to the agents folder or to the vault root). |
| `read_memory_note` | Read a note by virtual path. Optional `include_version: true` adds an opaque version of the full stored snapshot, composing with line ranges and backlinks. Default responses are unchanged. |
| `read_memory_notes` | Read 1–20 notes in one call. Returns one `notes` entry per requested path, in request order: `{ path, content }` on success or `{ path, error: { code, message } }` on failure. Per-path semantics match `read_memory_note`; a per-path failure never fails the call (only malformed arguments do). |
| `write_memory_note` | Atomic full-file write (or verbatim append with `append: true`); returns the byte count. Optional `expected_version` / `expected_absent: true` enables conditional writes and returns `{ bytes_written, version }` (required for `AGENTS.md`). |
| `write_memory_notes` | Write 1–20 notes in one call, validated all-or-nothing before writes; supports cross-links within the batch and core root files except `AGENTS.md`. If a write then fails, the call returns an error with the failed `path` and the `results` of the entries already saved. Later entries are not written. |
| `edit_memory_note` | Atomic search/replace; the search string must occur exactly once in the note as `read_memory_note` returns it, links included. Optional `expected_version` enables CAS edits (required for `AGENTS.md`). |
| `delete_memory_note` | Delete a single file, then remove the folders it left empty (see `MUNINN_PRUNE_EMPTY_DIRS`). Core root files cannot be deleted. |
| `rename_memory_note` | Move a note from `path` to `new_path`, rewriting every visible incoming link (aliases, headings, and embeds preserved) and the note's own self-references to resolve to the new location. The destination must not already exist (`destination_exists`); core root files cannot be moved. If another program changes the note or a linking note before the move, the call returns `conflict` and changes no note, so it is safe to repeat. |
| `read_note_properties` | Read a note's frontmatter properties as a JSON object in `{ properties }`. Absent, unterminated, or malformed frontmatter yields an empty object — never an error. Read gating matches `read_memory_note`; root core files are readable. |
| `update_note_properties` | Merge a JSON object into a note's frontmatter atomically under the per-target lock: each key is upserted with its JSON value, an explicit `null` deletes a key, and the body stays byte-identical. Supported on core root files too (enforcing line/byte caps, and requiring `expected_version` for `AGENTS.md`). Returns the full post-update `{ properties }` (plus `version` on CAS updates). |
| `load_session_context` | Render the scope's session-context (see [Session context](session-context.md#session-context)); returns `{ rendered, missing }`. Optional `include_layout: true` appends the layout and conventions document. |
| `append_diary_entry` | Append a timestamped section to `Agents/@/diary/<YYYY-MM-DD>.md`; a newly created file opens with a `# <YYYY-MM-DD>` H1, and an optional `title` makes the heading `## <HH:MM:SS> — <title>`. |
| `recall_memory_notes` | Search notes by content within the caller's visible set; returns ranked `{ path, score (0–1), snippets, modified_at }`. `filters` (frontmatter properties) is a required argument — pass `[]` for none. Supply at least one of `query` (full-text), `regex`, a non-empty `filters`, or the `modified_after`/`modified_before` time bounds. Paginated like `list_memory_notes`. Present unless `MUNINN_RECALL_BACKEND=off`. |

Property updates preserve `---` and Unicode line and paragraph separators
(U+2028 and U+2029) in keys and string values, including nested values.
When needed, Muninn writes the properties as escaped JSON inside the YAML
frontmatter block so those characters survive reading and later updates.
Updates sort top-level keys. Other properties keep their text and the comments
above them. If a property uses a YAML alias, or the whole block is written in
braces, Muninn rewrites the block without its comments and formatting.

## Private channel root

Keep ordinary notes in subfolders. Only these files can be written directly
under `Agents/@/`. You cannot delete or rename them through the tools.

| File | What belongs here | Limit |
|---|---|---|
| `PERSONA.md` | Agent identity | No file-specific cap |
| `PROMPT.md` | Working instructions | No file-specific cap |
| `RULES.md` | Session rules | 40 lines |
| `USER.md` | User preferences | 100 lines |
| `MEMORY.md` | Durable facts and pointers | 200 lines |
| `HEARTBEAT.md` | Work in progress | No file-specific cap |
| `AGENTS.md` | Collaboration brief | 200 lines and 65,536 bytes |

The first five files supply the [session context](session-context.md).

## Collaboration briefs

A compare-and-swap (CAS) write succeeds only if the stored version still matches
your read, or if a note you expect to be absent still does not exist.

`AGENTS.md` holds recent agreements, summaries, and links for one scope. Current tasks and progress belong in `HEARTBEAT.md`; detailed knowledge stays in canonical notes. The brief is optional and is not included in foundational session context or its onboarding missing-file list. Personal command templates live under `commands/<name>.md` under `Agents/@/`.

Read the brief using `read_memory_note` with `include_version: true`, then pass that exact version to `write_memory_note`, `edit_memory_note`, or `update_note_properties`. For an absent brief, pass `expected_absent: true` to `write_memory_note` instead. A conflict is an MCP error result with `code: "conflict"`; read again before deciding whether to retry. Batch writes, appends, deletes, renames, and incoming-link rewrites cannot change the brief. The byte cap applies both before and after wikilink expansion.

Versions identify stored bytes (SHA-256), not ordered revisions: identical content has an identical version, including after an A-to-B-to-A sequence. Comparison and replacement hold the same [striped write locks](deployment.md#write-locks-and-upgrades) used by ordinary writes. Independent Muninn processes sharing a vault must share those locks. External editors must cooperate with the locking protocol to obtain the same guarantees.

## Cross-note links

A short link such as `[[plan]]` searches the source channel. Use `[[topics/plan]]` to disambiguate within that channel. Use `[[Agents/team/plan]]` to select another channel or `[[/Actions/plan]]` for a vault note outside the managed folder. A missing local target stays local. To link to a note before you create it, include its folder, as in `[[topics/plan]]`. The link starts working when that note is created, while `[[plan]]` and Markdown links stay broken. A link that leads out of the vault, such as `[plan](/../plan.md)`, is kept as plain text and opens nothing.

For a link to `Agents/@/topics/plan.md`, Muninn stores `[[plan.1234567890abcdef|plan]]` and returns `[[Agents/@/topics/plan|plan]]` to MCP. It preserves aliases, headings and embeds. Markdown links use paths with the `.md` extension. Edits match the MCP view.

Use angle brackets for paths with spaces or parentheses, as in `[plan](<Agents/@/topics/June plan (draft).md#Budget>)`. Muninn counts this as a backlink to the note. Renaming the note changes only the path, keeping the label, angle brackets and `#Budget` fragment. Escape a literal `#`, `<` or `>` in the path with a backslash, as in `[plan](<June\#draft.md#Budget>)`. Muninn rejects a rename if it would put a line break inside the angle brackets.

In a Markdown table, an unescaped `|` inside a link splits the cell. When you write, append or edit text in a table, Muninn stores `[[plan|the plan]]` as `[[plan\|the plan]]`, and that is what you read back and what a later `search_string` must match. A table needs its `|---|` line: Muninn leaves the aliases you write in other lines alone. It changes only the text you send, so rows that were already there, or that someone edits outside Muninn, stay as they are.

Muninn keeps `[[...]]` and `[text](note.md)` in code blocks and inline code exactly as written. They are not links: they have no backlinks, and a rename does not update them. Versions before 1.10.9 changed them when saving, for example from `[[bin]]` to `[[Agents/@/bin]]`. Muninn cannot tell what the note said before, so correct those notes by hand.

Every reader of the source must be able to read the target. Muninn checks this when writing and renaming notes. After a move, it checks stored IDs against the current channel permissions before returning content.

If a note you link to moves where some readers of your note cannot read it, only that link changes: it reads `[[unavailable:1234567890abcdef|plan]]`. You can still read, edit and move the note within the same private folder or channel. Keep the placeholder as it is when you save, and Muninn stores the original link again, so it works once access returns. To drop the link, delete it or point it to another note. Saving the placeholder in a note that did not have that link, or moving the note to another channel, returns `path_not_permitted` with the placeholder.

If the target file is deleted, the link shows the stored name, such as `[[plan.1234567890abcdef|plan]]`. Renaming or rewriting the source keeps that link as it is, and it works again if the same file returns. A different note created at or renamed to the old path has another ID, so the link does not follow it. Edit the link to point to the new note. To replace a note without breaking links to it, overwrite its content instead of deleting it.

## Edit files in Obsidian

In Obsidian, keep the final `.<id>.md` when moving or renaming a managed note. The ID consists of 16 random lowercase Crockford Base32 characters. The destination folder determines who can read the note. Keep Obsidian's link updates enabled when changing the basename. To make a copy, create a new note through MCP so it receives a fresh ID. Duplicate IDs and duplicate virtual paths cause errors. If an interrupted rename left two files with the same ID, repeat that rename. It removes the old copy when both say the same and keeps both files when they differ. At startup Muninn logs the IDs that more than one file uses. Files without IDs are invisible inside the managed folder.
