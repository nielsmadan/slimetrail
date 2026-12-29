# 0008 — Scrub excluded sessions by rewriting the index

**Status:** accepted

**Recorded:** 2026-12-25, from the exclusion list

## Context

Some transcripts must not be opened or copied, for example while they hold a leaked credential. The
index keeps the full text of every session it saw, and an ordinary delete leaves that text behind:
the contentless FTS5 table only marks postings as deleted, and SQLite keeps old content in free
pages and the write-ahead log. Older index files and staged snapshots can hold it too.

[0004](0004-never-silently-miss-a-session.md) forbids leaving a session out silently.

## Decision

Readers ask one predicate, `exclude::Guard`, about names before they open anything, and database
queries filter listed rows in SQL.

Opening an index with a list first makes sure the index holds nothing of the listed sessions. A
scrub takes `lifecycle.lock` exclusively, deletes the rows in every namespace, merges the full-text
segments, writes a copy with `VACUUM INTO` and puts it in place of the old file. It also removes
index files of every other version, a log without a usable database, and all staging. If it cannot
get the lock, the command fails.

One FTS5 `optimize` can finish an earlier merge and stop, with deleted postings still in the
segments. The scrub repeats it until one segment without deleted rows is left. It then checks the
copy, before the copy replaces the index: no segment may have deleted rows, and every posting must
belong to a stored document. If the check fails, so does the command.

A row can hold a listed file's text without matching the list, because the file was moved after it
was indexed. Initially any run that dropped a row emptied the record, and a run with a list
scrubbed again before answering. This was later narrowed in two steps:

1. A refresh inspects the dropped rows and removes from `exclusions.json` only entries that could
   be affected — all path entries, all entries when a dropped source (or unseen Codex
   `.jsonl`/`.jsonl.zst` twin) still exists on disk or when a summary-only Antigravity `#session=`
   row is dropped, that agent's entries for database-backed or ancestry-tracked agents
   (Antigravity, Devin, OpenCode, or unknown agents), and any session ref matching a dropped row's
   key or dependencies. Dropping a vanished file-backed session that matches no listed ID under an
   ID-only list preserves the record and skips scrubbing.
2. Connections now use `PRAGMA secure_delete=ON` (instead of `FAST`, which left freed overflow and
   freelist pages unzeroed and let subsequent allocations embed old bytes in live overflow page
   tails). When a drop under a path-entry list affects only path entries on an index whose every
   write since creation or the last full rewrite used `secure_delete=ON` (tracked by the additive
   `secure_writes` table's `refresh_seq`), the post-drop scrub cleans the index in place under the
   exclusive `lifecycle.lock` without `VACUUM INTO`: it merges FTS5 segments until one segment with
   no tombstones remains, runs `PRAGMA incremental_vacuum` until `freelist_count` is 0, checks that
   every `search_fts_docsize` rowid belongs to a stored `search_documents` row and segments are
   settled, runs `PRAGMA wal_checkpoint(TRUNCATE)` requiring `busy=0` and all frames checkpointed,
   checks that no active `-wal` or `-journal` remains, and fsyncs the database before updating
   `exclusions.json`.

Verification is split by scrub path:

- **Drop refreshes (in-place cleanup):** settled FTS5 segments (`<= 1` segment, 0 tombstone pages),
  every `search_fts_docsize` rowid present in `search_documents`, `freelist_count == 0`,
  `wal_checkpoint(TRUNCATE)` with `busy == 0`, `log >= 0`, and `log == checkpointed`, and no
  non-empty `-wal` or `-journal`. Under SQLite's `contentless_delete=1` FTS5 storage, no normal
  insert or delete path can leave a posting whose rowid is absent from `search_fts_docsize` once
  segments are settled; direct shadow-table corruption is left to full rewrites. Any failure leaves
  `exclusions.json` absent and errors out.
- **List changes, `forget`, older-build upgrades, and ambiguous drops (full rewrite):** the full
  `VACUUM INTO` copy plus the `fts5vocab` posting-instance scan (`postings::check`) alongside
  settled segments. Whenever `secure_writes` is absent, empty (cleared automatically by the
  `secure_writes_rebuild` trigger whenever `settings.coverage_pending` changes, covering older
  `FAST`-era coverage rebuilds that exit before `refresh_seq` advances), or behind
  `settings.refresh_seq`, the next drop does one full rewrite and seeds `secure_writes` on the fresh
  copy.

`exclusions.json` in the index directory records what the index holds nothing of. A scrub removes it
first and writes it last, so an interrupted scrub is done again. A later run whose list that file
covers skips the scrub after checking that no matching row exists. A writer about to index a session
the file names takes the matching entries out of it first.

slimetrail 0.4.0 uses the same index file and knows nothing of the record, but it increments
`refresh_seq` on every refresh. The record stores that number and counts only while it is still the
index's own. This avoids an index version bump, which would make every user rebuild.

A left-out session is reported by the informational `sessions_excluded` diagnostic. The same
diagnostic names list entries that matched nothing, since a mistyped entry protects nothing. For the
same reason a config file that was asked for by name but does not exist stops the run: a list must
not vanish silently.

Rejected alternatives:

- Deleting rows with `secure_delete` alone, which leaves FTS5 postings in place.
- Enabling FTS5's `secure-delete` option: SQLite rejects `secure-delete` on `contentless_delete=1`
  tables (`'secure-delete' may not be used with a contentless_delete=1 table`), and switching
  `search_fts` away from `contentless_delete=1` breaks installed v10 binaries (plain `content=''`
  fails on `DELETE FROM search_fts`, external content silently orphans postings under `AFTER DELETE`
  triggers, and contentful FTS5 fails on `'delete-all'` during coverage rebuilds while duplicating
  folded text). Bumping the index version would force every user to rebuild and prevent rolling back
  by swapping the binary alone.
- Deleting the whole index, which costs a full rebuild for one session.
- `VACUUM` in place, which needs a temporary copy and a log of the same size as well.
- Marking exclusions as incomplete results, which would make every run with a list exit 1.

## Consequences

- Adding entries to the list costs one rewrite of the index and disk space for a second copy. With
  path entries on the list, deleting an unrelated file-backed session cleans the index in place
  without copying the database or running the `fts5vocab` scan, though the FTS5 segment merge still
  grows with the FTS5 index size; with an ID-only list, deleting an unlisted file-backed session
  updates the index without merging or rewriting.
- Existing v10 indexes written under `secure_delete=FAST` (or written after rolling back to an
  older binary) trigger one full rewrite on their next path-entry drop before in-place cleanup
  applies, ensuring no pre-existing unzeroed overflow tails survive.
- `PRAGMA secure_delete=ON` adds a modest write cost during index builds (zeroing freed FTS5
  segment pages during automerge).
- Under an ID-only list, manually moving an already-indexed unlisted-ID file into a listed
  session's folder or renaming it to embed a listed ID is indistinguishable from deleting that file
  without entering excluded paths; its rows are deleted so nothing is returned, and unreachable
  text in deleted postings or free pages remains until the next rewrite (such as `forget`).
- A scrub deletes newer index versions, which pruning otherwise keeps, because this version cannot
  check them.
- A run without the list can index a listed session again. The next run with it scrubs again.
- `tail` opens an existing index when it is given a list, which narrows
  [0007](0007-tail-reads-without-the-index.md). It still never creates one.
