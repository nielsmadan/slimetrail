# 0007 — `tail` reads a session's last entries without the index

**Status:** accepted

**Recorded:** 2026-12-12, from the index-free `tail` command

## Context

Apps that bundle slimetrail only to show recent context, such as the last turns of the session that
made a request, need one session's last entries. Building or refreshing the index for that costs a
first-run build and disk space the app has no use for, and a full store discovery takes seconds on a
large Codex store. [0004](0004-never-silently-miss-a-session.md) rejected a pure scan without an
index for answering queries across stores.

## Decision

`tail` reads one named session straight from its store and never opens the index. A reader's
`Source::locate` narrows discovery to the transcripts whose file name contains the session id; the
JSONL readers fall back to a full discovery when none of them is the session, and Cursor, whose id
is the file stem, needs no fallback. The result's completeness covers the files read: a damaged
transcript elsewhere in the store does not make it incomplete, and a copy of the session saved under
a file name without its id is not considered when one named after it exists. Everything about the
session itself keeps 0004's rules: an unreadable store or an unstable source is incomplete with exit
1, and a session missing from a complete inventory exits 2.

Database copies for Cursor, Devin and OpenCode go to a per-user scratch directory that the caller
supplies in the `Context`; the CLI uses `slimetrail-tail-<euid>` under `TMPDIR`.

Rejected alternatives:

- Opening the index for `tail`, which brings back the first-run build.
- A full discovery on every call, which costs seconds for one session.
- Reading the transcript backwards, since entry indexes are positions in the whole session.

## Consequences

- `tail` cost grows with the session's size, not with the number of entries asked for.
- Narrows 0004 for single-session reads only; queries across sessions keep the index.
- Narrowed by [0008](0008-scrub-excluded-sessions-by-rewriting-the-index.md): with an exclusion list,
  `tail` clears an existing index first, unless only dropped sessions are left to clear.
