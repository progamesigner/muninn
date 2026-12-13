# Design

## Context

The `add-channels` review (`/code-review high`) reported six findings against the `channels` branch. See proposal.md.

## Goals / Non-Goals

Fix each finding with a regression test, keep existing behavior where the findings do not require a change, and keep the leak guard's explicit `write_denied` when only a forbidden target matches. This does not change the reader-set order itself.

## Decisions

- Region-aware resolution applies everywhere a link is resolved (write, rename retarget, backlink edges), not only on writes. Resolving differently on write and in backlinks would make a rename miss channel referrers and leave dangling links.
- Forbidden candidates still resolve when nothing else matches, so a shared note linking a scoped-only target still gets `write_denied` rather than a silent dangling link.
- A generation counter replaces the dirty flag because it needs no per-index bookkeeping by the watcher; each index records the generation it reconciled at, read before reconciling so an event during the reconcile triggers another.
- Rename keeps refusing when a visible channel referrer is not writable. Skipping it would silently break a link in a folder other agents share; refusing names the blocking note.
- Hidden channel segments are rejected rather than exempted from hidden filtering, which keeps the filter's single exemption (the agents folder).

## Risks / Trade-offs

- Shared notes written outside Muninn that linked into a scope by bare basename now resolve to a shared note of the same basename when one exists.

## Migration Plan

None. Persisted backlink snapshots are recomputed for changed notes only; resolution of unchanged notes updates when they or a same-basename note next change, or on the next full rebuild.
