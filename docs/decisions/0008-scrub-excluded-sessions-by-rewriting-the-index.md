# 0008 — Scrub excluded sessions by rewriting the index

**Status:** accepted

**Recorded:** 2026-12-25, from the exclusion list. Changed 2026-12-30: clearing goes on after a stop
and copies the file only when it has to.

## Context

Some transcripts must not be opened or copied, for example while they hold a leaked credential. The
index keeps the full text of every session it saw, and an ordinary delete leaves that text behind:
the contentless FTS5 table only marks postings as deleted, and SQLite keeps old content in free
pages and the write-ahead log. Older index files and staged snapshots can hold it too.

[0004](0004-never-silently-miss-a-session.md) forbids leaving a session out silently.

## Decision

Readers ask one predicate, `exclude::Guard`, about names before they open anything, and database
queries filter listed rows in SQL.

Opening an index with a list first makes sure the index holds nothing of the listed sessions. It
deletes the rows in every namespace, merges the full-text segments that still hold deleted rows, and
removes free pages and the write-ahead log. It also removes index files of every other version, a log
without a usable database, and all staging.

**The merge goes on after a stop.** One `optimize` is a single transaction: a caller that is stopped
loses all of it, and on a large index a series of callers with time limits never finishes. FTS5's
`merge` command does the same work in committed parts and stores its position. A negative page count
starts a pass over all segments, and starts it again if a writer has added a segment since. A positive
one goes on with an unfinished pass, so slimetrail uses that when finishing the pass removes every
deleted row. FTS5 cannot go on with a pass over fewer than four segments once a writer has added
others, so such a pass keeps writers out. The merge runs beside readers. Only the first step and the
last one need `lifecycle.lock` exclusively. Both are short, unless the last one copies the file. If
they cannot get the lock, the command fails.

**A query hands the work over.** On a large index it asks for the background worker before the long
part begins, so that the work goes on when the query is stopped, whether or not another caller comes.

**The file is copied only when its pages may hold old text.** Every connection uses
`PRAGMA secure_delete=ON`, which zeroes freed pages and the gaps in used ones. Releases up to 0.7.0
used `FAST`, which leaves old bytes in free pages and in the tails of overflow pages. The additive
`secure_writes` table holds the `refresh_seq` of the last write under `ON`, and two triggers empty it
when an older build writes without advancing that number. While it is current, clearing in place is
enough, also when the list grows and when listed rows were found. This includes text of sessions that
were indexed and dropped before their entry was added: it is in deleted postings, which the merge
removes, or in pages that were zeroed. Otherwise, and always for `forget`, a `VACUUM INTO` copy takes
the place of the file. A copy cannot go on after a stop. It starts again, but the merge before it is
kept.

**A run checks before it records.** Each of these must hold, or the command fails:

| Check | When | What it finds |
|---|---|---|
| No segment has deleted rows | always | An unfinished merge. |
| Every `search_fts_docsize` row has a stored document | always | A row deleted without its postings. |
| No free pages, and an empty write-ahead log | always | Old text outside the tables. |
| Every posting has a stored document | list changes, `forget`, when a listed row was removed, and before any copy | Postings that lost their `search_fts_docsize` row, which only damage to FTS5's own tables can cause. |

The last check runs beside readers, and counts only while FTS5's structure record is the one it was
made for. Any write to the full-text index changes that record. The check reads the row IDs from the
full-text index's leaf pages and skips the positions in between. SQLite's `fts5vocab` table gives the
same answer, but took 60 to 70 % of a full rewrite, because it returns every position of every
posting. The tests compare both on random histories. The page scan also reads pages that belong to no
segment any more, which `fts5vocab` never sees. In return, `fts5vocab` also reads the positions, so it
can fail on damage inside them. Such damage does not leave a deleted document's posting. Neither
verifies that a posting's text is the document's own.

A row can hold a listed file's text without matching the list, because the file was moved after it
was indexed. A refresh therefore inspects the rows it drops and removes from `exclusions.json` the
entries that could be affected: all path entries, all entries when a dropped source (or unseen Codex
`.jsonl`/`.jsonl.zst` twin) still exists on disk or when a summary-only Antigravity `#session=` row is
dropped, that agent's entries for database-backed or ancestry-tracked agents (Antigravity, Devin,
OpenCode, or unknown agents), and any session ref matching a dropped row's key or dependencies.
Dropping a vanished file-backed session that matches no listed ID under an ID-only list preserves the
record and skips clearing.

`exclusions.json` in the index directory records what the index holds nothing of. Clearing adds
entries only at its end. Before it deletes a row, it takes back the whole record: the row can hold
text of a file that has since moved to where another entry lists it, and once the row is gone no later
run could notice. The entries come back with the new ones if the run completes and nothing else was
written. If no row matches, the record stays, and callers whose list was already cleared go on. A
later run whose list that file covers skips the scrub after checking that no matching row exists. A
writer about to index a session the file names takes the matching entries out of it first.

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

- Adding entries to the list costs one read of the full-text index, and a merge if it holds deleted
  rows. With path entries on the list, deleting an unrelated file-backed session costs a merge, which
  grows with the index. With an ID-only list, deleting an unlisted file-backed session updates the
  index without merging.
- Merging in parts can take longer in total than one `optimize`. Clearing after an unrelated session was
  deleted took about 40 % longer in one comparison at 3.3 GB and 6 % longer at 11.6 GB. In exchange
  other processes can use the index meanwhile, and a stop costs about a second of work.
- The posting check and a copy cannot go on after a stop. Callers that all stop sooner than those
  take never finish by themselves. The background worker and `slimetrail index` do.
- A query spends at most 240 s on clearing and then names the command that finishes the work. That is
  below the five minutes after which many callers stop a command themselves.
- An index last written by an older binary is copied once, which needs free space for a second copy.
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
