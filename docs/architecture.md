# Architecture and privacy

- [Decisions](#decisions)
- [Refresh and query lifecycle](#refresh-and-query-lifecycle)
- [Excluded sessions](#excluded-sessions)
- [Reading without the index](#reading-without-the-index)
- [Append mode](#append-mode)
- [Generations and visibility](#generations-and-visibility)
- [Index storage and search](#index-storage-and-search)
- [Matching](#matching)
- [Live search and background maintenance](#live-search-and-background-maintenance)
- [Search execution](#search-execution)
- [Private SQLite snapshots](#private-sqlite-snapshots)
- [Database change keys](#database-change-keys)
- [Security boundary](#security-boundary)

The CLI captures environment, current directory, clock and IANA time zone once. Core functions
receive a `Context` and explicit options. Refreshes take `RefreshOptions`: a mode
(`RefreshMode::Query` or `Full`), the writer-lock wait, a build policy and an optional `Observer`
that receives `RefreshEvent`s (waiting, rebuild progress, ingest progress). The library writes
nothing to stderr; the CLI renders those events. The CLI resolves `--agent` values, including
`current` from `AGENT_HARNESS`, into the `Filter`'s agent set; an empty set means every agent in
`Agent::ALL`, the one list the library and CLI derive their agent sets and names from. With
`--session` and no `--agent`, the CLI fills the agent set from the refs instead. The removed 0.1.0
agent flags are recognised only from clap's own unknown-argument error, so option values and
`--help` keep clap's normal handling. Library callers choose `CaseMode::Smart`, `Sensitive` or
`Insensitive` in `SearchOptions`; the CLI's case flags map onto it, and the library resolves smart
case before choosing candidates. The Rust library is an implementation seam; the external
compatibility boundary is [CLI JSON v1](user/json.md), not serialized internal models. There is no
Python import API.

## Decisions

The choices behind this design are recorded as decisions: [a Rust CLI with a versioned JSON
contract](decisions/0002-rust-cli-with-versioned-json.md), [a disposable incremental
index](decisions/0003-disposable-incremental-index.md), [never silently missing a
session](decisions/0004-never-silently-miss-a-session.md), [private database
snapshots](decisions/0005-never-open-agent-databases-through-sqlite.md), [live source
reconciliation in search](decisions/0006-search-reconciles-live-sources.md), [reading a session's
last entries without the index](decisions/0007-tail-reads-without-the-index.md) and [scrubbing
excluded sessions by rewriting the
index](decisions/0008-scrub-excluded-sessions-by-rewriting-the-index.md).

## Refresh and query lifecycle

For sessions and timeline, `src/api.rs` opens one `IndexSession`, refreshes selected agents, then
queries from the same session. Every session holds the non-versioned `lifecycle.lock` shared for its
lifetime, so concurrent invocations read side by side. Opening first tries the lock exclusively,
once and without waiting. If it succeeds, it checks for older index files to prune and removes
legacy `staging/slimetrail-snapshot-*` and stray `staging/tmp-*` directories before taking the
shared lock. Index v3 sessions also hold a shared lease. Index v2 sessions hold an exclusive lease.
Without a writer, the index database is opened read-only, and an index that does not exist yet reads
as empty.

Writes need the exclusive `writer.lock`, a 0600 file with the same checks as the lifecycle lock. The
refresh code takes it itself and holds it only for discovery and writes; the read-write connection
exists only inside that guard, so no public method can write without it. With it held, the schema is
created inside `BEGIN IMMEDIATE`, re-reading `user_version` in the transaction. Each refresh first
increments the index-wide `settings.refresh_seq`, before it discovers anything, and each agent's
finish records `published = generation` and the run's sequence number alongside its status. A query
records `refresh_seq` at the start of each refresh, then waits up to 5 s for the writer lock. If it
gets it and every selected agent was published by a refresh that started after that point, it skips
its own refresh and reuses those runs' stored diagnostics; otherwise it refreshes. Either way it
checkpoints the WAL best-effort (`TRUNCATE`), then opens a read transaction and pins its snapshot
before releasing the lock, so all of its reads see one published state. A query that cannot get the
lock in 5 s answers from the last published state inside one read transaction, with `incomplete:
true` and a `refresh_in_progress` diagnostic, or `coverage_rebuild_pending` while a coverage rebuild
is unfinished (also when it does get the lock). `slimetrail index` waits up to an hour. A wait is
reported to the observer as `RefreshEvent::Waiting`; the CLI prints `waiting for another slimetrail
refresh…` only for `slimetrail index` with stderr on a terminal. Rewriting the index to clear
excluded sessions is reported as `RefreshEvent::Clearing`, which the CLI prints for any command but
`tail`, also with stderr on a terminal. Full refreshes
(`RefreshMode::Full`, used by `slimetrail index`) do not pin a snapshot themselves; every query API
pins one after its refresh, whichever mode it used, as do `IndexSession::visit_documents` and
`visit_search_documents`. Apart from that wait timing out, an index-busy error can only come from
the 5 s shared `lifecycle.lock` wait at open, which a v2 session or startup cleanup can cause by
holding the lock exclusively.

Each session stages its private snapshots in its own directory: it creates `staging/tmp-<random>/`
(0700), creates and exclusively locks `owner.lock` (0600) inside it, then renames the directory to
`staging/proc-<pid>-<random>/`. When the session closes, the directory is removed if it holds
nothing but `owner.lock`; otherwise it is left for a later sweep. At open, a `proc-*` directory
whose `owner.lock` can be locked belongs to a dead process and is removed; one without `owner.lock`
is left alone. Different indexes have independent snapshot staging.

`src/sources/` discovers identities before emitting entries. Native header/row identity wins over a
filename guess. Each `Entry` has a dense display index and a `source_id` based on a native identity
plus emitted-item ordinal, or physical-record ordinal plus emitted-item ordinal. These are stable on
unchanged reread and append, not across arbitrary rewrites. Parent provenance is optional when the
store only establishes automation/subagent status.

Discovery includes native archives and child sessions. Codex discovery also reads the
`<name>.jsonl.zst` rollouts Codex compresses when idle, decoding every zstd frame while reading; a
plain `<name>.jsonl` beside one is the session and the compressed copy is ignored. Duplicate session
identities prefer the live source, then newer source mtime, then deterministic path order. Every
JSONL reader walks the shared ringleader archive and keeps only transcripts whose positive format
marker names its own agent (Codex `session_meta`, Droid `session_start`, Pi `session`, Cursor
untyped records with a top-level `role` and a `message` object, Claude message/title records), so
one label folder can mix agents without mislabelling. An archived Cursor transcript reads its
metadata only from the chat directory named after it (`<id>/meta.json`, `<id>/store.db`), so a
Claude companion directory is never consulted as a Cursor chat. A file whose first identifying
record is foreign but names no agent, or that is ambiguous/malformed, is diagnosed once, by the
Claude reader (by the Codex reader for a compressed `.jsonl.zst`, which only Codex reads), and never
attributed.

The index fingerprints file dependencies using device, inode, size, nanosecond mtime and ctime,
including companion-file presence. Droid settings, Cursor metadata and database sidecars
participate. Devin and OpenCode use per-session change keys, not file metadata. Codex title
records are parsed once per observed title-file fingerprint into a shared immutable final-title
map; later records, including empty titles, win. A Codex session's fingerprint covers its own
transcript and a hash of only its own final title (a separate `title_mark` field), not the title file's
stat, so a new thread appended to `session_index.jsonl` leaves every other Codex session reusable,
and a rename invalidates only the renamed session. A title file that cannot be read is read once
more; if that also fails, each session keeps the title hash from its cached fingerprint (sessions
without one get an unavailable marker), so nothing is invalidated, and discovery adds one
`source_unavailable` diagnostic for the agent; sessions reparsed meanwhile may lack titles and are
stored for recheck (see [append mode](#append-mode)). Malformed title records are likewise reported
once per refresh as an agent-level `malformed_metadata` diagnostic, not on each session, so the run
stays incomplete while they persist. Available root prefixes are canonicalized; missing or
inaccessible suffixes retain their lexical identity. All roots are serialized and SHA-256 hashed
into a namespace. Source availability is diagnosed only for selected agents, so an inaccessible
unselected store does not abort healthy queries. Every source/session/entry/document relationship
includes namespace and owning source, so identical IDs from different roots cannot mix. Namespace
garbage collection is deferred; removing the index remains a full reset.

Antigravity discovers explicit conversation IDs from a private summary database snapshot and
the native conversation and transcript directories. It resolves workspace, parent, title, archive
status and expected step count once per discovery, carrying immutable per-conversation metadata in
each `RawSession`. The fingerprint covers the conversation database and its SQLite sidecars, the
two transcript exports and annotation, plus a hash of the resolved metadata and per-session
metadata diagnostics in `title_mark`. Changes to unrelated summary rows leave healthy sessions
reusable. Optional history and cache failures are discovery advisories, so deletion reconciliation
can proceed and repairing those files clears the advisory on the next discovery.

Refresh covers the selected agents before cwd/date/kind filtering. It discovers all of them first
and estimates each agent's pending work (see [build estimates](performance.md#build-estimates)); the
gate (`estimate::gate`) then decides from those estimates alone. Under a build limit with per-agent
admission (`BuildPolicy::Limit` with `Admission::PerAgent`, used for non-interactive sessions and
timeline queries and after declining an interactive build), agents are admitted smallest first while
the total estimate fits; the others are left unrefreshed with an `index_required` diagnostic and
answer from their last published state. When no admitted agent has pending sessions and no selected
agent was ever published, nothing is refreshed and the API returns an incomplete envelope with the
command's empty data. All-or-nothing admission (`Admission::AllOrNothing`, used by interactive CLI
queries) instead fails with `Error::IndexRequired`, carrying the estimate of every agent with
pending work, as soon as any agent does not fit, whether or not it was published, so the CLI can
prompt before any session is indexed. `BuildPolicy::Inline`, the `RefreshOptions` default and what
`slimetrail index` uses, admits everything. The writer-lock wait and an unfinished coverage rebuild
answer from the published state before the gate and never fail this way. The gate runs before any
source, session or entry row is written, but not before every write: by then the writer has created
the schema if needed, persisted the effective coverage and incremented `refresh_seq`. Discovery's
private snapshots are released once the gate has decided. Gated agents' snapshots are dropped, and
each admitted agent after the first whose discovery holds snapshots is discovered again just before
its ingest, so one agent's database copies are not kept alive while another agent parses; the
progress totals follow the new estimate. After each agent's ingest, the summed time of its
successful source ingests (parse and write) and the bytes they parsed are added to the `throughput`
table under the coverage the ingest ran at, when at least 1 MiB was parsed; a failed or churning
source adds nothing, and a rejected append resume that fell back to a full parse counts the whole
transcript. The coverage a build uses is decided in one place: the index's stored coverage once any
agent has a published generation, any source is stored or a coverage rebuild is pending, and
otherwise the caller's coverage, so the first build's coverage choice applies. Unchanged sources
reuse parsed entries. Changed sources are reparsed one at a time, streaming into a transactional
savepoint; a transcript whose reader stored an append state and that only grew resumes where its
last parse stopped (see [append mode](#append-mode)). A source is reused only when its cached
identity, dependency list and fingerprint equal the ones discovery just observed and discovery
attached no private snapshot to it, since an attached snapshot is a reader's request to reparse; the
live dependencies are not fingerprinted again. A source stored for recheck is never reused, and
`slimetrail index` also rechecks an append source whose prefix a query refresh only spot-checked. A
partial source with an unchanged fingerprint is reused like a fresh one and its stored diagnostics
are replayed, so the result stays incomplete until the source changes. Database dependencies are
trusted at ingest, because the private snapshot's acquisition checks are their consistency boundary.
A reader names its live transcript through `Source::transcript` (the JSONL readers for Claude,
Codex, Cursor, Droid and Pi do), and that file is still checked: it is stat'ed just before and just
after the parse, and is stable only if its device and inode are unchanged and it either grew or kept
the same size, mtime and ctime. A same-size in-place rewrite, a truncation, a replacement or a
removal is a change, as is a parse whose identity differs from discovery's when `Source::drifted`
reports that the source's dependencies changed since discovery; otherwise such a parse fails.
Cursor's transcript is checked even though its database is snapshotted. Antigravity also checks
its per-conversation fingerprint before and after parsing, covering both exports, the database
sidecars and annotation. A change retries once, at
the same source path or else at the rediscovered source of the same identity (so a Codex rollout
decompressed mid-refresh is reread from its plain file); repeated churn rolls back and marks
coverage incomplete. A transcript appended during its parse is stored as stable with the
discovery-time fingerprint, so the next refresh picks up the rest. Stable malformed sources may
publish their good entries with persistent diagnostics. Failed old rows are retained for recovery
but excluded from current query results.

## Excluded sessions

`Context::exclusions` holds the parsed [exclusion list](user/excluding.md). Every reader builds an
`exclude::Guard` from it and asks it about a path before opening or listing that path; shared
databases filter listed IDs in SQL. A reader that left something out sets `Discovery::excluded`,
which travels apart from diagnostics because those make a result incomplete. The API adds
`sessions_excluded` after it has computed `incomplete`, and the note is never stored. The guard also
records which entries it matched. A reader hands them on in `Discovery::matches`, and
`exclude::Matches` works out which entries matched nothing in the stores the run enumerated. As a second
line, `src/sources/mod.rs` wraps every reader when there is a list and drops excluded sessions the
reader still found.

`src/index/scrub.rs` clears the index. `IndexSession::open` calls it before taking its shared lock,
as does `tail` when an index exists, and `slimetrail forget` runs it for any list that is not
empty, even if the index is already clear. It holds
`lifecycle.lock` exclusively, so no other session, snapshot or background job is using the index
while it deletes the rows in every namespace and their paths in stored diagnostics, merges the FTS5
segments, and replaces the file with a `VACUUM INTO` copy. `src/index/postings.rs` merges and checks
the copy. The write-ahead log is checkpointed and removed before the rename, since one
left beside the new file would be replayed into it. It also adds the exclusions to every queued
background job; a worker that took a job before then rechecks the queue after opening the index and
starts over with the new exclusions.

The last step writes the exclusions to `exclusions.json`, with the index's current `refresh_seq`. An
open whose list that file covers only checks that there are no matching rows. Index files of other
versions are deleted without a rewrite. A writer updates the number after each increment, so a
version that does not know the file makes it stale, and takes out the entries that match a session
it is about to index. A refresh that drops any row removes the whole record, since an ordinary delete
leaves text behind and the row may be a listed file's from before it was moved. With a list,
`IndexSession::publish` then gives up its shared lock, scrubs, and takes the lock again. Refreshes run
with a list are published with number 0, so that a process without one does not reuse them. With a list, a query does not reuse a refresh another process
published either, and rows such a process added are withheld from every read
([0008](decisions/0008-scrub-excluded-sessions-by-rewriting-the-index.md)).

## Reading without the index

`slimetrail tail` (`api::tail`, in `src/index/tail.rs`) never opens an `IndexSession` and never creates
the index directory ([0007](decisions/0007-tail-reads-without-the-index.md)). It shares
`select` and `parse_verified` with exact reads in `src/index/exact.rs`: the same duplicate and
completeness diagnostics, transcript stat check, identity check and contiguous entry indexes. It
asks the reader to `Source::locate` the session. The default is a full `discover` with an empty
cache. The JSONL readers walk the same roots and archives once but read only the headers of files
whose name contains the id; if none of them is the session, they read every header. Cursor keeps
only the transcript named after the id, since its id is the file stem. Inventory completeness
therefore covers only the files read, and duplicate resolution (live, then newer, then path) runs
among them. The session is parsed from its start, since entry indexes are positions in the whole
session, keeping only the last N entries of the selected kinds in memory. An unstable parse is
retried once; a second one returns `source_unavailable` without data. Antigravity, Cursor, Devin and
OpenCode get staging, a `proc-*` directory with an `owner.lock`, like an index session's, under
`Context::scratch_dir`, which the CLI sets to `slimetrail-tail-<euid>` under `TMPDIR`. Each such
call sweeps the directories of dead processes there, so database copies from a killed `tail` are
removed by the next one. The sweep removes any dead `proc-*` directory it finds, so the scratch
directory must belong to slimetrail alone and pass the same canonical source-overlap check as an index.

## Append mode

Append mode applies to uncompressed Claude, Codex, Droid and Pi transcripts, whose shared JSONL
reader stores a `SourceState::Append` with each parse. It records the length of the transcript's
complete, newline-terminated prefix, a SHA-256 digest of each 1 MiB chunk of that prefix
(`PREFIX_CHUNK`), whether the prefix was last only spot-checked, its line, entry and malformed-line
counts, the file's device and inode, a fingerprint of the companion files whose change forces a full
reparse (Droid settings), and the session metadata as of that boundary. `sources.state` holds it in
a versioned envelope; a state that does not decode or has another version means a full reparse. When
a source with an append state is not reused, refresh hands the state to the reader. The reader opens
the transcript once and resumes only if the device and inode match, the file is at least as long as
the prefix, the companion fingerprint is unchanged, and the chunks it checks, read through that
handle, hash to their stored digests. A query refresh checks the first chunk and the chunks
overlapping the last 1 MiB of the prefix: a prefix of up to 2 MiB is checked in full, and a longer
one costs at most 3 MiB of hashing however long the transcript grows. `slimetrail index` checks
every chunk, and also resumes (with a whole-prefix check) every source whose prefix was only
spot-checked, even when its fingerprint is unchanged. That is a deliberate trade-off: an in-place
rewrite confined to the unchecked middle of a prefix longer than 2 MiB, in the same file and not
shrinking it, is not detected by query refreshes, which keep the entries indexed from the old bytes
until `slimetrail index` finds the mismatch and reparses the transcript in full. On success the
reader parses only the tail and numbers entries after the stored count. The index deletes only the
entries at or after that count and the native-title document, updates the session row in place, and
writes the new state in the same savepoint. Any mismatch is rejected before an entry is emitted, and
a resumed parse that fails for any other reason is rejected as well; the savepoint rolls back and
the source is reparsed in full. A final line without a newline is parsed and indexed but left out of
the state, so it is reread once completed. A final line without a newline that is not valid JSON is
skipped while the file was modified less than 10 minutes before the command started
(`Context.now_ms`), and the parse sets `recheck` without a diagnostic. Readers set `recheck`
whenever a parse result depends on something outside the session's fingerprinted dependencies:
besides such a recent torn line, an unreadable Codex title index and unreadable Cursor `store.db`
metadata. A source stored for recheck is visible but never reused, so each refresh rereads it
(resuming when it has an append state) until the line is completed or old enough to count as
malformed, or the metadata is readable again. The torn-line rule also applies to Cursor transcripts
and, through the title index, to every Codex session parsed while the title index ends in such a
line. Codex index titles are reapplied on every parse, so a title change resumes with no new bytes.
Compressed `.jsonl.zst` rollouts and Cursor transcripts always reparse in full: Cursor's last entry
takes a fallback timestamp from metadata and its `store.db` changes constantly.

## Generations and visibility

Each agent's refresh generation is bumped, and persisted as incomplete, only after its discovery
succeeds and before source changes commit. A discovery that fails outright leaves the generation and
the visible sources untouched and records the failure diagnostics with status incomplete, so the
previous state stays queryable with `incomplete: true`. A source is visible when its status is fresh
or partial and its generation is at least its agent's last published generation, so a killed run
never hides the rows it already replaced. A normal read comes after the process's own refresh (or a
coalesced one) and therefore sees one published generation. A stale read, which is always exit 1,
may also see sources that another live run has already replaced. Only complete discovery permits
deletion of missing sources. When enumeration is incomplete, fresh and partial sources not seen in
the run whose generation is at least the published one are moved up to the new generation at the end
of the agent's run, so a source a partial inventory omitted stays visible. A restart refreshes again
before querying, so interrupted ingestion does not silently present mixed generations as complete.
Source modules receive cache metadata and never open the index.

## Index storage and search

The current file is `index-v8.sqlite3`, created with `auto_vacuum=INCREMENTAL` before any table and
kept in WAL mode, so the `-wal` and `-shm` sidecars sit beside it. Every connection uses
`synchronous=NORMAL` (corruption-safe in WAL, and the index is disposable), `foreign_keys=ON`,
`secure_delete=FAST`, a 64 MiB `journal_size_limit` and a 30 s busy timeout. `secure_delete=FAST`
zeroes deleted content on the b-tree pages it occupied when that costs no extra I/O, and every
refresh that writes ends with `PRAGMA incremental_vacuum`, which removes free pages from the file,
so deleted transcript text does not linger in the database file's free pages. Deleted postings do
linger in the FTS5 segments until SQLite merges them. Schema, parser and
search normalization changes can require a new index version. The index version is independent of
JSON protocol version 1. Version 8 rebuilds the cache because adding the Antigravity CLI store root
changes every root namespace. A coverage rebuild decodes persisted
session metadata to recreate title documents.

Within a version, `PRAGMA application_id` marks the table layout. An index with the current version
and an older layout is deleted at open and rebuilt once the process acquires the exclusive lifecycle
lock. Commands fail with exit 2 if that layout is still present when they try to read it. The
non-versioned `lifecycle.lock` covers all versions. Slimetrail keeps an older index until v8 holds a
visible published session and a later open acquires the exclusive lock. Pruning removes only exact
recognized older index filenames, with sidecars removed before their database. Newer versions are
preserved, except when [excluded sessions](#excluded-sessions) are cleared.

Entries hold original text, which `read` and `entries` return in full. Each entry also records
whether it is ordinary text, a tool result, or a duplicate (Claude's string `toolUseResult`
repeating the same record's `tool_result`). A tool result's text is stored split in two columns
whatever the coverage: `text` up to its last 2 KB and `text_tail` after it, with `tail_start`
recording the split; reads concatenate them. That stored text is distinct from the searchable text.
`src/index/coverage.rs::searchable_start` decides, per coverage, whether an entry is searchable and
from which byte offset. A search document stores that offset as `text_start`, plus flags for
non-ASCII/NUL data in the searchable slice `text[text_start..]`, but no copy of the text. Native
titles produce one search document per session, with `text_start = 0`; derived titles do not. The
FTS5 table is contentless (`content=''`, `contentless_delete=1`). The writer inserts the
ASCII-lowercased slice into it directly, so the index holds trigram postings but no normalized copy
of the searchable text. A delete trigger on search documents removes their postings, including for
cascaded deletes. `verify_integrity` runs SQLite's integrity, foreign-key and FTS5 integrity checks
and checks that documents and FTS rows have equal counts. It then takes a deterministic sample of up
to 100 documents, evenly strided by `document_id`, recomputes each one's searchable slice from its
entry or title, and checks its non-ASCII and NUL flags, the entry's stored tail split and that its
first trigram matches. The document child-key index includes entry index, avoiding growing
per-session scans during deferred foreign-key checks.

Coverage applies to the whole index and is stored in the one-row `settings` table. A new index takes
the configured coverage. After that, queries use the index's stored coverage even when the config
differs. They never rebuild for coverage; searches report the difference with an informational
`coverage_mismatch` diagnostic. Only `slimetrail index` reconciles the index to the config. Under
the writer lock and before its refresh, it first records `coverage_pending`. It then clears FTS with
`'delete-all'` and empties the search documents in one transaction with the delete trigger dropped
and foreign keys off, so SQLite can truncate the table instead of deleting row by row, and recreates
the trigger. It recreates the documents from stored entries and native titles, committing every
10,000 rows or 64 MiB of text and reporting `RefreshEvent::Rebuilding` progress. Finally it sets
`coverage` and clears `coverage_pending` in one commit, then runs `PRAGMA incremental_vacuum`. No
transcript is reparsed; the rebuild counts toward the run's `elapsed_ms` but not toward any build
estimate. Search scans sources directly during a pending coverage rebuild. While `coverage_pending`
is set, no refresh except the one completing the rebuild writes anything, including
`RefreshMode::Query` library refreshes. Sessions, timeline and those refreshes report a
`coverage_rebuild_pending` diagnostic with `incomplete: true`, and query results may be missing
matches because the search documents are partly rebuilt. The next `slimetrail index` restarts an
interrupted rebuild from the beginning.

## Matching

ASCII literal queries of at least three characters use a safely quoted trigram candidate query
against the folded FTS text: ASCII lowercase plus U+212A KELVIN SIGN → `k` and U+017F LONG S → `s`,
the only non-ASCII characters whose simple case folding reaches an ASCII letter, so the candidates
stay a superset in both case modes. A unit test checks that pair against the regex crate's folding,
and changing the folded text requires a new index version. Both case modes union NUL-containing
documents. Multiple positive literals use the OR of their quoted phrases. A short, non-ASCII or
NUL positive, or regex mode, disables the index prefilter. A compact tool-result document reads
only the stored tail. Both paths verify matches on the same searchable slice of the original text.
Rust regex verification of that slice is the final authority, including Unicode simple case
folding. The two-character fold only shapes candidates.

The library resolves `CaseMode::Smart` per pattern. The regex-syntax AST distinguishes literal
uppercase from syntax and detects trailing verbose-mode comments before wrapping. A multi-pattern
matcher counts leftmost-first, non-overlapping positive spans in each document. Whole-word
matching wraps verification in half word boundaries without changing candidate retrieval.
A whole-word literal match is always a
substring match, so the literal candidate set must stay a superset under any future candidate
scheme. Unicode word-boundary assertions push the regex crate off its lazy DFA for non-ASCII text,
so each document is first checked with the unwrapped regex and only matching documents run the
wrapped one. For `--all-match`, presence is tracked separately from the counted spans, so an
overlapping match still establishes presence. Both the positive and negative matchers see the same
entry filters and coverage.

Entry filters use the same normalized role, kind, automation flag and millisecond timestamp for
live entries and indexed documents. They restrict verification before match tallies, snippets and
top-N admission. An active entry filter excludes native-title documents; the kind filter alone does
not. Neither candidate selection nor stored data changes. Opt-in snippet locations copy the dense
normalized ordinal from the matching entry; a native title has no ordinal. Rewrites can shift these
positions, and search's existing prefix spot check does not promise to catch a middle rewrite during
an append.

## Live search and background maintenance

Search pins its reader before accessing cached source fingerprints and append checkpoints. Discovery
reconciles the live session identities against that snapshot. Complete inventories remove missing
sessions. Incomplete inventories retain unseen indexed sessions with a diagnostic. New or replaced
sessions are parsed through the native readers. Verified appends retain indexed entries below the
checkpoint, replace the native title, and rescan the remaining entries. All paths share matching
and coverage. Admission uses the merged indexed prefix, live tail and current native
title. Ranked search reduces complete live hits to the requested top N as sessions finish. Appended
sessions retain counts and bounded snippets until their indexed prefix is merged.

The CLI and Query-mode API resolve an exact ref against the selected native store. Read and entries
reuse a current indexed session; changed records are staged privately and validated before the first
entry is delivered. A read window passes inclusive ordinal bounds through this same visitor:
SQLite selects the bounded rows, and a live parse validates every emitted ordinal and reaches its
final status but stages only entries in range. An append clips its verified indexed prefix and
stages the in-range tail in the same order. Coverage diagnostics still describe the source, not
just the window. The renderer applies the mode after the bounds and counts characters only in what
it renders. Anchor presence and visibility are checked separately from source completeness.

After releasing the search snapshot, the CLI schedules maintenance for the agents with pending
changes. A paused output consumer can hold that snapshot until it finishes reading. Foreground
search consumes private database snapshots during discovery of their respective stores, then scans
the remaining file-backed sessions, prioritizing recently modified transcripts in unindexed stores.
Each index directory has a private queue of requested agents grouped by source namespace. Search
merges each request into the queue and elects one worker before spawning it. The worker takes
requests through the serialized refresh path. Concurrent requests for an agent already in flight
remain queued until a later pass covers them. A worker interrupted by its environment leaves readers
able to reconcile the same changes from source. Rust API callers can schedule maintenance via the
observer or call `refresh` explicitly.

## Search execution

For newest-first ASCII literal searches with over 8,192 FTS candidates, search first checks up to
16–128 recent sessions directly, depending on the requested result limit. Each direct check is
capped at 512 search documents and 1 MiB of entry text. If these sessions fill the requested result
window, the search can finish there. Otherwise the prefilter collects candidate document ids for the
in-scope session keys (FTS rowids ∪ NUL documents, kind filter applied) without reading text;
regexes and other unprefiltered queries scan every in-scope session instead. For `--not`, candidates
also include possible negative documents in sessions with an indexed candidate or a live positive
match. Negatives that cannot use FTS read those sessions in full. A bounded postings probe also
switches to a full scan of the candidate sessions if the negative is common, there are few
candidate sessions and each fits the direct-scan limits. An exact negative can stop indexed
verification of that session. Each session is hydrated with
visibility and kinds reapplied. Candidate ids are fetched by rowid seek;
a scan walks the session index in entry order with no sort. The metadata predicate rejects entries
before Rust decodes their text, although SQLite can still evaluate the existing payload projection.
`--sort recent`, `least-recent` and `oldest` walk sessions by `updated_at`
newest or oldest first or by `started_at` oldest first (sessions without that time last, ties
ordered by score, agent, id), emit each session once its tie group is complete and stop after
`--max-results`; `--sort score` and `first-match` keep a bounded top-N and emit it at the end. A
hit's first-match time is the earliest timestamp of a matching entry, from the indexed prefix and
the live tail alike. Sessions sharing a walk timestamp must all be scored before the first hit in
that group can be emitted. `search_each` streams hits to a callback that returns `ControlFlow`;
after `Break` the returned result holds exactly the hits delivered, including the one that broke,
and `search` is `search_each` with a callback that always continues.

Count mode shares the admission logic but aggregates complete live sessions immediately and
adds each remaining candidate session once. It skips recent probes, ranking, snippets and hit
streaming. No per-session hits are retained.

Read pages stream entries but
must count all the text in the rendered session or selected window to calculate `total_chars`.
Timeline selects event metadata only, retaining in-window events and missing-timestamp counts without loading entry text. See
[performance](performance.md) for measured costs.

## Private SQLite snapshots

Original agent databases are **never opened through SQLite**, even with `mode=ro`: SQLite could
create or modify native sidecars. Instead `src/sources/sqlite.rs` retains read-only OS handles for
the DB/WAL and observes SHM/rollback-journal metadata. It captures all pre-copy identities and
timestamps, then copies the DB and WAL with `std::fs::copy`, which tries an APFS clone
(`fclonefileat`) on macOS and `copy_file_range` (a reflink on btrfs/XFS) on Linux. A copy whose
length differs from the captured length is rejected as changed during copy. `fs::copy` reopens the
source by path, so it is not tied to the retained handles; the post-copy check compares both the
path's and the retained handles' identities and timestamps with the captured ones, which detects a
replacement made before or during the copy. Length mismatches, replacements or churn reject the
attempt; it retries once. Source SHM contents are never copied.

Accepted copies live in fresh 0700 directories under the session's own staging directory (for
`tail`, its scratch directory), with 0600 files. `fs::copy` carries the source's mode across, so
each copy is set to 0600 immediately; the 0700 directory protects it in between. SQLite opens only
the private copy read-write for WAL recovery, then enables `query_only`; its locks and sidecars stay
private. Shared snapshot handles let all changed sessions from one backing database use the same
accepted copy. A snapshot disappears when the last discovery or session holding it is dropped: right
after the build gate for agents not ingested next (see refresh above), otherwise after the agent's
ingest. Startup removes only abandoned staging in that index's staging directory (see above), and
`tail` only in its own `slimetrail-tail-<euid>` directory, never other temporary directories.

Clean rollback-mode databases are supported; a nonempty rollback journal is rejected rather than
attempting potentially unsafe recovery, including recovery involving original master-journal paths.
This is metadata-validated quiescence, not an atomic OS snapshot or protection against adversarial
metadata forgery. A continuously changing source can remain unavailable.

## Database change keys

Antigravity opens each changed conversation database from its own private snapshot and streams
its `steps` rows in index order. Native rows establish membership, status and text. The reader
indexes JSONL record offsets in both exports and loads candidate records for the current step as
needed. Matching uses the native identity, timestamps at exported precision and relevant text.
Supplemental text needs a matching precise timestamp or agreement between the full and compact
exports. Rewind versions with conflicting content are diagnosed when their association cannot be
established. Changed conversations reparse in full. Legacy `.pb` conversations use available
exports and the summary step count to check coverage. See the [native store reference](reference/antigravity-cli.md).

Devin and OpenCode snapshot their databases and enumerate their sessions even on an otherwise
unchanged refresh, then reuse unchanged entries. Cached sessions alone cannot prove that the
inventory is complete.

Devin discovery reads a per-session change key from the snapshot in one pass. The key includes the
session's `message_nodes` row count, maximum `node_id` and maximum `rowid`, plus its `sessions` row
(title, working directory, creation time, `last_activity_at`, `main_chain_id`). A subagent child
`ID/AGENT` uses its parent's key plus its `subagent_heads` `chain_node_id` and `updated_at` when
that column exists. The source fingerprint is the SHA-256 of that key, so only sessions whose key
changed get the snapshot and are reparsed. Each Devin parse also stores a content hash in
`sources.state`, covering every `message_nodes` column the parse reads for the rows it loads plus
the `sessions` row and, for a child, its head row. Query refreshes trust the change key. `slimetrail
index` additionally recomputes the content hash of every session it would otherwise reuse and
reparses any whose hash differs, so an in-place edit that leaves the change key unchanged is picked
up only by `slimetrail index`.

OpenCode's per-session key covers the fields the reader uses from `session_v2` (including
`revert`, `title` and `time_updated`), the `session_message` row count, maximum `seq`, maximum
`rowid` and maximum `time_updated`, and the `session_part` row count, maximum `rowid` and maximum
`time_updated`. Parts can be deleted and reinserted or updated in place, and some edits do not
change the session's `time_updated`. Each parse stores a content hash of the session, message and
part rows it reads. `slimetrail index` recomputes that hash for sessions it would otherwise reuse.

## Security boundary

The index contains private session data and possibly secrets. Index directories must be 0700 and
files, locks and journals 0600. Existing insecure, symlink or multiply linked index files are
rejected. `tail`'s scratch directory holds database copies under the same 0700 and 0600 rules; it
sits under `TMPDIR`, which on Linux may be a shared `/tmp` outside an encrypted home. Canonicalized
paths reject source/index overlap in either direction. Discovery avoids recursive symlink traversal
into unrelated stores. Core diagnostics omit entry text, but ordinary query output intentionally
includes transcript data and identifiers.

Tests use synthetic fixtures. The opt-in real benchmark uses a separate private repo-local index,
emits only aggregate metrics, discards search stdout, sanitizes stderr and removes its entire owned
workspace in `finally`. It does not use the default XDG index or mutate a real transcript to
simulate incremental refresh. See the [benchmark procedure](tests/search-performance/README.md).
