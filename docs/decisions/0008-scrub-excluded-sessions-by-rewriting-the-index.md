# 0008 — Scrub excluded sessions by rewriting the index

**Status:** accepted

**Recorded:** 2026-12-25, from the exclusion list. Changed 2026-12-30: clearing goes on after a stop
and copies the file only when it has to. Changed 2026-12-31: Antigravity parent links are stored, and
sessions are reused under a shorter list. Queries answer while a dropped session is cleared.
Changed 2027-01-02: `policy_matches` records matched exclusions for complete Antigravity
inventories so narrowed lists detect masked intermediate ancestors.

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

**Queries answer while drops are cleared.** When a refresh drops a session that disappeared from its
store, the list has not changed, and no row matches it. What is left of the session are deleted
postings and nothing else. A query then answers at once, adds the informational `index_clearing`
diagnostic, and leaves the merge to the background worker. The price is that a successful query no
longer proves that the files hold nothing of a dropped session. `forget --check` stays the proof.

No answer can hold those remains. Hits, counts, scores, order and snippets are computed from the rows
of `search_documents`, `entries` and `sessions`, which the drop deletes in the transaction that
publishes it. The full-text index only proposes row IDs. It hides deleted ones, and a proposed ID is
matched again against the text stored under it. `sessions`, `timeline`, `read` and `entries` read rows
only, and `tail` never reads the index.

Only a refresh finds a file that moved to a listed path, and queries with the list write none during
the clearing. So `sessions` and `timeline` read what changed from the sources then, as `search` does. If
a store cannot be read completely, or an agent is over the build limit, a refresh would keep the rows it
did not see. During the clearing, those whose file cannot be seen any more are left out instead, since
one could have moved to a listed path, and the answer says so and is incomplete.

This holds only for drops. A query waits as before if the list has an entry that was never cleared,
if a listed session was indexed again, if an older build wrote since this one last cleared the index, or
if the state on disk does not prove that only drops are pending. The additive `pending_drops` table is that proof: the entries that
drops took out of `exclusions.json`, the exact record they were saved beside, and the `refresh_seq`.
It counts only while both still match. Older builds do not know the table. They find the entry
missing and clear before they answer.

If no worker can be started, or one failed to clear, the query clears the index itself and shows the
error. A worker that did not finish is replaced by the next query, but only three in a row: some
sandboxes kill every process that a command leaves behind, and queries would announce a clearing that
never ends. The query after that clears the index itself.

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

**Antigravity parent links are stored, and cleared with the text.** With a list, Slugline has to know
the parent and root in every conversation database, and opening them all dominated each search. The
additive `conversation_links` table keeps these links per namespace and database. They name
conversations, so they are listed content themselves: clearing deletes a row that names a listed
conversation, and also uses the rows to find sessions that only their links tie to one. It follows
Slugline's rule, per store folder. Matching a folder's rows against another folder's list entries
would remove sessions that the next refresh adds again, and clearing would never end. In two rare
cases it hides more than Slugline: below an ancestor whose files are listed by path, and beyond the 64
ancestors that Slugline follows. Each is cleared once, because the rows in between go too.

A session can be indexed without its links, by an older build or a run without a list, or with a
parent link erased because an earlier list hid an intermediate ancestor. `forget --check` then
answers `not_checked` until a run with the list has judged the session. What counts is the list the
session was last read or kept under, and for Antigravity the matched subset recorded in
`policy_matches` during a complete inventory without a drifted parse, not whether the run was
complete. A run with the list removes what it cannot judge, so an unreadable session neither keeps
its old text nor blocks the answer for ever. The price is that those sessions are read again later,
all of them if the inventory of a whole folder fails half-way.

Links are only evidence for the text they were read with. Any new version of a session therefore
deletes its links, also when an older build writes it, and the next run with a list reads them again.

Older builds do not know the table. Triggers do this for them. Three gaps remain, and all are accepted:

- An older build that clears does not look into the table. If a visible session names a listed
  conversation only as its root, that build reports the index as clear while the row still holds the
  ID, and it keeps that session's text, as it always did. The next run of a current build finds and
  clears both.
- A child's row goes on naming a parent whose database is gone, as the child's own database and
  session data do.
- An older build that rereads a conversation whose database has become unreadable drops its text
  without withdrawing the record in `exclusions.json`. Deleted postings of a listed conversation's
  descendant can then remain while `forget --check` of a current build answers `clear`. The rows show
  nothing of it, so only a `forget` removes them.

**A stored session outlives a change of the list, in both directions.** A row is reused if a read under
the active list would store the same. Nearly everything a list changes in a visible session shows in
its dependencies or fingerprint. [Three effects on Antigravity
conversations](../architecture.md#reuse-under-another-list) do not, and the rows they can concern are
read again. A reused row is stamped with the active list, so older builds, which trust the stamp, stay
correct too. The one exception is an archived copy without a parent when a list is first set.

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
- Letting the trigger on `conversation_links` also delete the rows that name the deleted conversation.
  When an older build deletes a listed root, the child's row is the only evidence that the child's
  text has to go. Without it, a later `forget` leaves the text.
- Keeping the stamp of the list a row was read under. Clearing, exact reads and `forget --check` would
  each have to consider two lists, and older builds would go on reading everything again.
- Recording per row whether the list affected it. Older builds would not write the mark. What is stored
  already tells which rows can be affected.
- Marking exclusions as incomplete results, which would make every run with a list exit 1.
- Answering during the clearing after an entry was added as well. The index can then still hold rows
  of the listed session, and the caller has just asked for its text to go.
- Keeping new commands out while a clearing waits for its last step. Six loops of queries without a pause
  did not hold up the clearing of a 3.4 GB index, and closing the index made some of them wait longer.

## Consequences

- Adding entries to the list costs one read of the full-text index, and a merge if it holds deleted
  rows. With path entries on the list, deleting an unrelated file-backed session costs a merge, which
  grows with the index. With an ID-only list, deleting an unlisted file-backed session updates the
  index without merging.
- Merging in parts can take longer in total than one `optimize`. Clearing after an unrelated session was
  deleted took about 40 % longer in one comparison at 3.3 GB and 6 % longer at 11.6 GB. In exchange
  other processes can use the index meanwhile, and a stop costs about a second of work.
- While drops are cleared, `sessions` and `timeline` cost as much as a search beside a busy writer. With
  a build limit they list the sources twice, once to apply it. A query can wait some seconds when the
  clearing needs the index alone. Commands that overlap without any gap for an hour, three times in a
  row, would leave the clearing to the next query, which then fails after 60 s.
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
- A run without the list can index a listed session again. The next run with it scrubs again. When
  callers take turns with different lists, each run whose list names a session that another caller's run
  has indexed has to clear it again. It does not read the other sessions again.
- `tail` opens an existing index when it is given a list, which narrows
  [0007](0007-tail-reads-without-the-index.md). It still never creates one.
