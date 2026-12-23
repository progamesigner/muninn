# Working on Muninn

Muninn keeps an agent's long-term memory as Markdown files in a directory that people also open in Obsidian or a text editor. Read README.md for what it promises, then docs/architecture.md for how a note is stored and who may read it.

## What good work looks like here

A note is often the only copy of what an agent learned, so losing or half-writing one is the worst failure. When you touch the write path, work out what a crash or a second writer halfway through would leave on disk.

The Markdown files are the source of truth. People move and edit them while the server runs and while it is stopped, so everything else has to be rebuildable from the vault. A feature that is only correct for changes made through the server is not finished.

A caller reads its own private notes and the channels it was granted, and nothing else. Leaks tend to come through indirect routes such as links, search results and error messages, so check every way your change can show one note's content or existence to another caller.

Vaults grow for years. A write that rescanned the vault once for every link has shipped before, so check what your change costs on a large vault.

## How to know a change is right

- CI runs these in order, and all of them pass before a change is done:
  `cargo fmt --all -- --check`, `cargo clippy --all-targets --all-features -- -D warnings`, `cargo clippy --all-targets -- -D warnings`, `cargo test --all-features`, `python3 tests/mtls.py`, `cargo test`.
- Both feature sets matter because the default build leaves out the ranked search backend and the distributed roles.
- For a bug, first write a test that fails because of it. The table in docs/architecture.md says which test file covers which behavior.
- If your change touches files on disk, also test it against an edit made behind the server's back: move or rewrite a file directly, then call the tool.
- A diff in tests/snapshots means every client sees a different tool schema. Accept it only when you meant to change the schema.

## Writing the documentation

- When a user or operator would see a difference, update the guide in docs/ in the same change. The table in README.md lists the guides by task.
- Say what Muninn does not guarantee as plainly as what it does, and do not document a guarantee that no test holds.
- Tool descriptions and error messages are documentation too, read by a model in the middle of a task. Tell it what to do next.
- Examples use invented names and notes, never content or tokens from a real vault.
