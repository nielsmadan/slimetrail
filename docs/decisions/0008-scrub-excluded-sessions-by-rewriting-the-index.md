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
scrubbed again before answering. This was later narrowed: a refresh now inspects the dropped rows
and removes from `exclusions.json` only entries that could be affected — all path entries, all
entries when a dropped source (or unseen Codex `.jsonl`/`.jsonl.zst` twin) still exists on disk or
when a summary-only Antigravity `#session=` row is dropped, that agent's entries for database-backed
or ancestry-tracked agents (Antigravity, Devin, OpenCode, or unknown agents), and any session ref
matching a dropped row's key or dependencies. Dropping a vanished file-backed session that matches
no listed ID under an ID-only list preserves the record and skips the rewrite.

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

- Deleting rows with `secure_delete`, which leaves FTS5 postings in place.
- Deleting the whole index, which costs a full rebuild for one session.
- `VACUUM` in place, which needs a temporary copy and a log of the same size as well.
- Marking exclusions as incomplete results, which would make every run with a list exit 1.

## Consequences

- Adding entries to the list costs one rewrite of the index and disk space for a second copy. With
  path entries on the list, so does every refresh that drops an indexed session; with an ID-only
  list, deleting an unlisted file-backed session updates the index without a rewrite.
- Under an ID-only list, manually moving an already-indexed unlisted-ID file into a listed
  session's folder or renaming it to embed a listed ID is indistinguishable from deleting that file
  without entering excluded paths; its rows are deleted so nothing is returned, and unreachable
  text in deleted postings or free pages remains until the next rewrite (such as `forget`).
- A scrub deletes newer index versions, which pruning otherwise keeps, because this version cannot
  check them.
- A run without the list can index a listed session again. The next run with it scrubs again.
- `tail` opens an existing index when it is given a list, which narrows
  [0007](0007-tail-reads-without-the-index.md). It still never creates one.
