# 0006 — Search reconciles live sources and updates the index in the background

**Status:** accepted

**Recorded:** 2026-12-01, from the November 2026 hybrid search change

## Context

Under [0004](0004-never-silently-miss-a-session.md), every search refreshed the index synchronously,
so a fresh session was not searchable until a refresh finished, a first search on a large history
hit the build gate, and a search waited behind another process's refresh. 0004 had rejected a
detached background build because agent sandboxes kill it.

## Decision

Search reads one index snapshot and reconciles it against the selected stores itself: new and
rewritten sessions are parsed directly, verified appends are searched as indexed prefix plus live
tail, and sessions missing from a complete inventory are dropped. After releasing its snapshot, the
CLI hands the agents with pending changes to a single elected background worker per index.
`sessions` and `timeline` keep the synchronous refresh and build gate.

## Consequences

- A session is searchable as soon as its agent writes it, and search never waits for the writer
  lock.
- The background worker is an optimization, not a correctness dependency: if a sandbox kills it, the
  next search reads the same changes from source, so 0004's exit-0 guarantee still holds.
- A search over a large unindexed history does the parsing work itself and can be slow, which the
  interactive first-match preview softens.
- Narrowed by [0008](0008-scrub-excluded-sessions-by-rewriting-the-index.md): with an exclusion list,
  `sessions` and `timeline` read live sources too while a dropped session is cleared.
- Partially supersedes [0003](0003-disposable-incremental-index.md) and
  [0004](0004-never-silently-miss-a-session.md) for search.
