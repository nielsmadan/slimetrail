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

[Slugline](https://github.com/nielsmadan/slugline) owns discovery, parsing, exclusions and private
database snapshots. Slimetrail owns the CLI, index, search and timeline. `src/lib.rs` re-exports
Slugline's `sources` and `src/model.rs` re-exports types such as `Agent`, `SessionKey`, `Session`,
`Entry` and `EntryOrigin`. The external contract is [CLI JSON v1](user/json.md). `src/dto.rs`
projects the shared types onto that contract, including `automated` for entries.

The CLI captures environment, current directory, clock and IANA time zone once. `src/roots.rs`
passes Slimetrail's `ANTIGRAVITY_DATA_DIR` to Slugline as `ANTIGRAVITY_APP_DATA_DIR` and delegates
default root resolution. When `config.toml` sets `[stores]`, `ResolvedStores` merges configured
folders with the resolved defaults per agent, deduplicating by canonicalized identity and omitting
absent `HOME`/environment defaults for configured agents (and an absent default archive) so callers
with different environments resolve the same set. `Context::discovery` and `Context::discovery_for`
resolve relative roots against the working directory and set exclusions and indexing mode for every
reader, including `tail`, so Antigravity reads reconcile whole conversations.

Refresh options include the mode (`RefreshMode::Query` or `Full`), writer-lock wait, build policy
and an optional `Observer`. The CLI renders `RefreshEvent`s for waits, rebuilds and ingest progress.

The CLI resolves `--agent` values, including `current` from `AGENT_HARNESS`, into the `Filter`'s
agent set. An empty set selects every agent in `Agent::ALL`. With `--session` and no `--agent`,
the CLI fills the agent set from the refs. The removed 0.1.0 agent flags are recognised only from
clap's own unknown-argument error, so option values and `--help` keep clap's normal handling.
Library callers choose `CaseMode::Smart`, `Sensitive` or `Insensitive` in `SearchOptions`. The CLI's
case flags map onto it, and the library resolves smart case before choosing candidates.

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
stray `staging/slugline-snapshot-*`, legacy `staging/slimetrail-snapshot-*` and `staging/tmp-*`
directories before taking the shared lock. Without a writer, the index database is opened read-only,
and an index that does not exist yet reads as empty.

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
the 60 s shared `lifecycle.lock` wait at open, which startup cleanup or a concurrent scrub can
cause by holding the lock exclusively.

Each session stages its private snapshots in its own directory: it creates `staging/tmp-<random>/`
(0700), creates and exclusively locks `owner.lock` (0600) inside it, then renames the directory to
`staging/proc-<pid>-<random>/`. When the session closes, the directory is removed if it holds
nothing but `owner.lock`; otherwise it is left for a later sweep. At open, a `proc-*` directory
whose `owner.lock` can be locked belongs to a dead process and is removed; one without `owner.lock`
is left alone. Different indexes have independent snapshot staging.

Slimetrail supplies its private staging directory to `slugline::sources::registry_in` or
`source_for_in`. When `[stores]` is configured for an agent, `src/index/multi.rs` wraps one Slugline
reader per resolved root (plus overflow archives and extra Codex `archived_sessions` roots) in a
`MultiSource` that merges inventories, reports missing or unreadable configured folders and archives, enforces cross-store
Antigravity archive lineage exclusions when exclusions are active across multiple Antigravity
stores, and deduplicates archived copies while preserving live-vs-live duplicate identities.
`Source::inventory` returns the discovered sessions, diagnostics, advisories and exclusion matches.
A `RawSession` carries a key, source path, dependencies, fingerprint and optional snapshot. Native
header or row identity takes precedence over a filename guess.

Each `Entry` has a dense display index and a source-specific ID. A split record can produce several
entries. The `--human-only` filter and timeline prompt counts use `role=user`, `kind=message` and
`automated=false`. See [native session stores](reference/overview.md) for identity and archive rules.

Slugline fingerprints file dependencies by device, inode, size, nanosecond mtime and ctime,
including companion-file presence. Devin and OpenCode use [per-session change keys](#database-change-keys).
Codex adds a digest of each session's final title to its transcript fingerprint. An unreadable
title index produces an agent-level `source_unavailable` diagnostic. Unchanged sessions can keep
their previous titles. A session parsed during the outage gets a recheck.

Antigravity combines the summary inventory with conversation files and transcript directories.
Its fingerprint includes local files and a digest of resolved metadata and diagnostics. Unrelated
summary changes can leave a session reusable. History and cache failures can appear as advisories.
Slimetrail reports them as incomplete and can still reconcile deletions from a complete inventory.

Without `[stores]`, the index hashes the serialized `Roots` into one legacy namespace so existing
indexes are not rebuilt. When `[stores]` configures an agent (or archives for an archive-capable
agent), that agent hashes its sorted per-agent `AgentRoots` into its own namespace while
unconfigured agents keep the legacy namespace. Available prefixes are canonicalized; missing or
inaccessible suffixes retain their lexical identity. Every source, session, entry and document
belongs to one namespace, so identical IDs from different root sets stay separate.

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
otherwise the caller's coverage, so the first build's coverage choice applies.

`src/index/cache.rs` supplies Slugline with a `DiscoveryLookup` for the current namespace. Reuse
requires the same source, key, dependencies and fingerprint, with no pending recheck or attached
snapshot. A row last read under another exclusion list has to meet [further
conditions](#reuse-under-another-list). A stable partial parse can be reused, for Antigravity [only if
the current reader made it](#partial-sessions-of-an-older-reader). Slimetrail replays its
diagnostics and the result stays incomplete. Full refreshes also verify database content
hashes and revisit [spot-checked prefixes](#append-mode).

`src/index/refresh.rs` streams each changed source into a savepoint. `parse_checked` checks the
key, source and consecutive entry indexes. The file named by `Source::transcript` must keep its
device and inode and either grow or keep its size, mtime and ctime across the parse. For a growing
file, retaining the discovery fingerprint lets the next refresh pick up later writes. Database
readers use the consistency checks on their snapshots. Antigravity also checks its dependencies
before and after parsing.

On a rejected resume, inconsistent parse or source change, Slimetrail discards provisional
output and rediscovers without a cache lookup. Refresh and live search retry from the start once;
refresh tries the same path first and then the same key. Exact reads (`read` and `entries`) retry
transient enumeration failures and parse inconsistencies out of a shared budget of up to six
targeted key lookups with short backoff so a running session can settle without rescanning the
whole store. If several resumes fail, refresh and live search can share
a complete retry inventory for files with no separate title mark. Each later retry checks the key,
source, dependencies, fingerprint and reader's drift test before using that inventory. Sessions
with title marks get fresh discovery. A changed identity or source drift, such as a
Codex rollout decompressing during refresh, can produce `source_changed` and another inventory
check on the next run. Repeated failure gives `source_unavailable` and hides the previous entries, except
for a [partial session of an older reader](#partial-sessions-of-an-older-reader).
Callback failures such as index write errors propagate directly.

### Partial sessions of an older reader

A new Slugline version can read more of an Antigravity session that an earlier one read in part,
although none of its files changed. `sources.state` therefore holds the number of the reader,
`ANTIGRAVITY_READER_VERSION`, for each Antigravity row that stays partial. `store::cache_with` withholds a partial
row without that number, or with a lower one, from reuse, so the session is read once more. If it
stays partial, it gets the number and is reused from then on. Complete rows and rows of other agents
carry no number and are not affected.

Builds that do not know the number overwrite `state` whenever they write a row, and leave it alone when
they reuse one. So a number always belongs to the text beside it, and several builds can share an index.

The stored result stays, without the number, if the new read fails or asks for a recheck. Searches,
`read` and `entries` also answer from it. Each of them adds `source_unavailable` to the stored
diagnostics, and the next run tries again. Without an exclusion list, the failed read is not retried
in the same run. The result does not stay if the reader reports the session as excluded. With an
exclusion list, it stays only if another inventory returns the session unchanged, because one that
changed, moved or went missing could be hidden by now. After that check the session is read once
more.

## Excluded sessions

`Context::exclusions` holds the [exclusion list](user/excluding.md) parsed by Slugline. Readers
check paths and companion files before opening them and filter listed session payloads in shared
databases. `IndexSession` also applies `MultiMatcher` (combining Slugline's `ExclusionMatcher`
across all resolved store roots) to discovered keys and dependencies. Within one operation,
`IndexSession` shares a single `MultiMatcher` across `visit_sessions_with`, `store::cache_with`,
`keepable`, and `inventory` (and similarly across all agents during `refresh::plan`, plus across
`timeline` event and session reads), backed by an in-memory `MatchCache` bound once per matcher
construction to the full `Exclusions` (including recorded file identities), the literal
`safe_matcher_root`-adjusted store roots, their `source_identity`-resolved identities captured at
construction time, and the working directory (falling back to checking `dependencies` are all
absolute when the roots are absolute and `cwd` differs). Each lookup checks the exact
`(SessionKey, dependencies)` tuple, and `matches_scope`/`try_with_cache` require both literal root
equality (so Slugline's lexical `store.path` and `roots` checks stay exact) and matching current
`source_identity` values (so any symlink flip invalidates reuse even when the lexical path is
unchanged). On the `Standing::Clear` fast path, `scrub::ensure` passes the caller's
`CallerScope` (`namespace`, `matcher_roots`, `cwd`) so `guard_for_caller` builds the legacy
namespace's guard from `matcher_roots` when their `source_identity` matches `meta.roots` and hands
that `MatchCache` off to `IndexSession` when `refresh_seq` has not advanced; per-agent `[stores]`
namespaces whose root shapes differ from `matcher_roots` still miss that handoff and build a fresh
cache for the operation. `MultiMatcher::antigravity_store` compares the current `source_identity`
of the queried path against the construction-time identities of each store (normalizing both the
path and each store against `cwd`, and rejecting paths whose innermost lexical or parent-resolved
store no longer matches canonically, while returning `None` for archived copies outside all
stores). Hot passes in `scrub` and `store` use a pass-local `StoreResolver` (single `cwd`, one
`MultiMatcher` per namespace) that caches resolved parent directories and checks `symlink_metadata`
per leaf file so repeated lookups do not repeat full component-wise canonicalization. `IndexSession` clears `match_cache` on `unpin()`, when releasing its
lease or reopening during lock waits, after `estimate()`, when `refresh_from` finishes, and before
replanning `Inventory::Released` agents; `rediscover` and `exact` retries clear the cache and
re-check uncached, and `Matches::describe` skips building a matcher when `self.entries` is empty or
no unmatched path survives skipped-store filtering. `Inventory.matches` reports omissions separately
from coverage diagnostics. `src/exclude.rs` tracks which stores the run examined and which list
entries matched. The API adds the informational `sessions_excluded` note after computing
completeness.

Each `sources.policy` value is the SHA-256 digest of the serialized effective list, including path
aliases. The `policies(policy, exclusions)` table stores the serialized `Exclusions` preimage for
each referenced non-empty policy (empty exclusions are recognized by digest without a row) and is
pruned via `NOT EXISTS` once no `sources` row across any namespace references a policy. The policy
hash covers the listed IDs, paths and aliases and leaves out the file identities Slugline records
for listed paths. On refresh, `store::keep_reused` advances both `generation` and `sources.policy`
for reused rows, so the value names the list a row was last read or kept under. The matcher also
checks admitted sources and stored keys, dependencies, and Antigravity parents before reads,
including rows added by a concurrent process. For Antigravity session refs, scrub and indexed reads
apply Slugline's rule to what the index knows (`src/index/lineage.rs`), separately for each
namespace and store folder: a conversation is hidden if its parent or root is listed by ID, or if
its parent is hidden. The parent stored with a session comes from the shared summaries and overrides
the one in the conversation's database. A link to an unindexed parent still counts.

With a list, Antigravity discovery needs the parent links in every conversation database. The
`conversation_links` table keeps what Slugline read, one row per namespace and database, so that an
unchanged database is not copied and opened again. Rows hold links, never a verdict, and Slugline
withholds those of hidden conversations. Searches, `read` and `entries` use the table without writing
to it. Only a search that read links the table lacks asks for a refresh, which stores them.

Triggers delete the links of a conversation when its source row is added, changes its fingerprint or
goes. A refresh saves links only if the database is still as it was when they were read. So a row
never says anything about text that was read from a later database, and `forget --check` can rely on
it.

Clearing removes a row if it names a listed conversation, if its conversation is hidden, or if it
cannot be read or its JSON contradicts its columns. Rows are matched only against the store folder
that holds the database, because another folder can hold a conversation with the same ID. New links
must pass the same check before they are stored or count as missing; otherwise clearing and refreshes
would undo each other for ever. A complete refresh removes rows whose database and session are both
gone. While the session is indexed, its row can be the only evidence that ties its text to a listed
conversation.

With Antigravity refs on the list, a refresh also removes sessions it could not judge: those that an
incomplete inventory left out, since they can be hidden, and those whose files could not be read
consistently. If a reread loses a session's text or title because its ancestry is unreadable, the refs
that were not unconditionally judged under the previous list leave `exclusions.json`, so its
postings are merged away. `policy_matches(namespace, policy, matched)` records the subset of a
list that matched during a complete Antigravity inventory (without a drifted Antigravity parse),
including absent paths and IDs checked against ancestors. Triggers delete it whenever an Antigravity
`sources` row is inserted or updated under that `(namespace, policy)` (including by older binaries)
or when the parent row in `policies` is deleted, and pruning deletes rows with no Antigravity
`sources` row left for that `(namespace, policy)`. An incomplete inventory or drifted parse never
writes a row, so any write falls back to the full list in `policies`. When the active list contains
Antigravity refs, `forget --check` reports `not_cleared` unless every Antigravity session has a
fresh or partial `sources` policy known in `policies` (except the empty list on a complete lineage),
the active list covers that policy's matched subset (or full list when no valid `policy_matches` row
exists), and for incomplete lineages the previous list also covers every Antigravity ref on the
active list, because absent matched entries could have hidden an intermediate ancestor and erased
its parent link from both `sessions` and `conversation_links`.

`src/index/scrub.rs` clears the index before `IndexSession::open` takes its shared lock. `tail`
checks an existing index. `slimetrail forget` forces a rewrite for a nonempty list. `Clearing` runs
the same steps for all of them:

1. Under an exclusive `lifecycle.lock`, it checks each namespace using its stored roots (either
   legacy `Roots` or per-agent `AgentRoots`) and removes matching sources and diagnostics, using
   `matching_path` for stored paths and `mentioned_in` for text such as a `#session=` locator. Other
   index versions and leftover staging are removed.
   If it removes a row, it takes back the whole `exclusions.json` first.
2. While a segment still has deleted rows, it merges FTS5 segments in parts of 4,000 pages. It holds
   `writer.lock` and shares `lifecycle.lock`, and gives both up about once a second, so readers and
   writers go on and several processes can take turns. Each part is a committed transaction. FTS5
   keeps the position in its structure record, so the next process goes on where a killed one
   stopped, also after a writer has added text. A merge of fewer than four segments cannot do that, so
   it keeps `writer.lock`. Rows that a writer deletes meanwhile need another pass. That pass keeps
   `writer.lock` too, so it is the last one.
3. `postings::check` reads every leaf page of the full-text index beside other readers and requires
   a stored document for each posting. It keeps `writer.lock`. The result counts only for the
   structure record it was made for. A drop that removed no listed row skips this step unless a copy
   follows.
4. Under the exclusive lock again, it repeats step 1, returns to step 2 or 3 if the full-text index
   has changed, and finishes. In place, that means removing the last free pages, checking segments
   and `search_fts_docsize` ownership, truncating the WAL and syncing the file. If `secure_writes` is
   not current, or for `forget`, it puts a `VACUUM INTO` copy in place of the file instead. Nobody
   else can use the index during the copy.

A session that waits for `writer.lock` closes its connection and releases `lifecycle.lock` first.
Otherwise it would keep a clearing process, which has `writer.lock`, from using the index alone. A query
whose wait ends without the lock answers from the last published index, without listed sessions and
with `refresh_in_progress`, also if a listed session is being cleared by then. The background worker keeps `lifecycle.lock` while it waits, up to 5 s: lists
are added to its job only while nobody else uses the index, so it cannot write with an outdated list.
`forget --check` (up to 5 s) and `IndexSession::verify_integrity` keep it too, and so do sessions of
older builds. If the index stays busy for 6 s at step 4, clearing therefore hands `writer.lock` back
once.

`Clearing::in_time` is the only place that decides whether a command stops early. A query spends up to
240 s on clearing, waits for other processes included, then fails with `ExclusionsUnfinished`. It asks
`Observer::search_needs_refresh` for the background worker, with no agents, since only the clearing is
left. On an index of 1 GiB or more it asks before the long part, because its caller may stop it at any
time. The worker waits up to 300 s for the query and then finishes the work. The request is made with
no lock held. `slimetrail index`, `forget` and the worker have no such limit. Queued background
jobs inherit both exclusions and configured `[stores]`. A worker rechecks the queue after opening the
index.

`exclusions.json` records the cleared list and the index's current `refresh_seq`. A later open
whose list the record covers checks for matching rows. A writer advances the sequence and drops
any list entries that match a session it is about to index. When a refresh drops or replaces
stored rows, `Cleared::record_drops` inspects the dropped `(key, dependencies)` rows and removes
only entries that could be affected: all path entries (a moved file could now sit at a listed
path), all entries when a dropped source path or unseen Codex `.jsonl`/`.jsonl.zst` twin still
exists on disk or when a summary-only Antigravity `#session=` row is dropped, that agent's
entries for database-backed or ancestry-tracked agents (Antigravity, Devin, OpenCode, or any
unknown agent), and any session ref matching a dropped row's key or dependencies. Dropping a
vanished file-backed session whose ID and dependencies do not match an ID-only list leaves the
record intact and skips the rewrite. Whenever the record no longer covers the active list,
`IndexSession::publish` has the index cleared again. If a list only grows and no
row matches it, the record keeps the earlier entries, so callers with the earlier list go on while the
new ones are cleared. Once clearing removes a listed row, every caller with a list has to wait for it
or take part in it. Refreshes with
exclusions publish sequence 0. A query with a list runs its own refresh. See
[ADR 0008](decisions/0008-scrub-excluded-sessions-by-rewriting-the-index.md).

### Reuse under another list

`store::cache_with` also admits rows whose `sources.policy` names another list, longer or shorter, if
that list is empty or its preimage in `policies` matches the hash. Most effects of a list on stored
content show in what reuse compares anyway:

| Agent | What a list changes in a session that stays visible | Where it shows |
|---|---|---|
| Claude, Droid, OpenCode, Pi | nothing | |
| Codex | the title from a listed title index | dependencies, title mark |
| Cursor | which chat metadata counts | dependencies |
| Devin | the messages of a parent or sibling of a listed subagent | fingerprint |
| Antigravity | title, folder and parent from listed summaries, history or cache files | dependencies, title mark, except for archived copies |

The dependencies of an archived Antigravity copy name only the copy, so there the parent does not
show. `AntigravityRow` in `src/index/store.rs` handles this and two more effects without a trace:

- **A parent from the conversation's own database or shared summaries** is left out without a trace
  when an entry hides it. A session ID can do that too, also one of another agent, if the parent's
  file name contains it. A live row without a stored parent is read again when any matched entry of
  its earlier list (or the full earlier list when no valid `policy_matches` row exists) is absent
  from the active list, so the earlier list cannot be overwritten with a narrower one while an
  erased parent link remains hidden.
- **Withheld text.** With a list, a conversation whose ancestry cannot be established is stored as
  partial and without text. It is read again whenever the list changes.
- **The parent of an archived copy** comes from the shared summaries, and only while a list is set. A
  copy with a parent is read again without a list or when the list hides the summaries, one without a
  parent when entries are gone and others remain.

There is one exception to the rule that a reused row equals a new read. When a list is first set,
archived copies without a parent are kept, because the first list would otherwise read all of them
again. Their parent is missing until the copy is read again.

A row is also read again when one of its diagnostics names a listed file or a listed entry matches its
key, dependencies or stored Antigravity parent. While a list is set, an Antigravity row of another list
needs a complete inventory without diagnostics or duplicate identities. If discovery does not return
the source of an exact read, there is nothing to compare the row with, so it is served only if the
active list has every entry of the earlier one. Append checkpoints of any known list can be resumed.

Live answers take the same rows from the index: `reconcile` in `live.rs` admits an Antigravity row of
another list if discovery returned its source and a refresh would reuse it. It then asks for a
background refresh, which brings the stamp up to date.

### Answers while drops are cleared

Entries that `record_drops` takes out are kept in the additive `pending_drops` table, with the record
text they were saved beside and the `refresh_seq`. The row counts only while both match. For a drop,
the shorter record goes to disk first, then the transaction that deletes the rows commits, then
`save_drops` writes the row. A kill before that leaves no proof, so the next command clears first. If a
refresh adds a session that matches a pending entry, the record is removed until the smaller row is
saved. The clearing empties the table after its last record. `scrub::standing` reads both and tells
three cases apart:

- `Clear`: the record covers the list.
- `OnlyDrops`: the record and the pending drops together cover it, no row matches it, and
  `secure_writes` is current.
- `Unclear`: anything else. The caller clears first.

With `OnlyDrops`, a query calls `Observer::start_clearing`, holding no lock. The CLI queues a job with
`search_refresh::request_clearing` and starts `refresh-search-index`, whatever the size of the index. If
the observer says no, the query clears the index itself. That is the default, so library callers wait
unless they pass an observer that takes the clearing on. The query checks `standing` again once it has
its lease back, since others can write during the call. If somebody hides the proof just then, it looks
again what is left (`scrub::hand_over`). `Drops` carries who clears, from the command down to the
clearing.

The queue counts the workers started since a build that knows this count last cleared the index. After
three that did not finish, or one that failed, `request_clearing` declines, and the query clears the
index and shows the error. A worker whose clearing finds the index busy tries again for an hour. Once
it gives up on a job, it takes only jobs that ask for a clearing, and that one only if asked again, until
a job ends another way. Other jobs wait for that or for the next worker.

`IndexSession.clearing` then marks the session. It publishes nothing, adds `index_clearing` to the
answer, and `sessions` and `timeline` take changes from `live_sessions`. The build limit applies as in a
refresh, but never asks for a build: agents above it keep their last state and get `index_required`.
For those, and if an inventory is incomplete, `live.rs` leaves out indexed sessions whose file cannot be
seen any more, with `incomplete_inventory`. `exact.rs` leaves them out as well and returns what the
source reported. A query that waits for `writer.lock` looks every 250 ms whether only drops are
left to clear, and stops waiting if so. Full refreshes, `forget`, the worker and the library's `refresh`
always clear before they report success.

## Reading without the index

`slimetrail tail` uses `src/index/tail.rs` to read directly from the store. It checks an existing
index only to clear excluded sessions, and leaves drops to the background worker as well. It shares
selection and parse verification with exact reads. It calls `Source::inventory` with the requested key
and no lookup. Claude, Codex, Droid and Pi check headers of files whose names contain the ID and fall
back to the remaining headers when none match. Cursor uses the exact file stem. Completeness covers
that lookup and parse.

The reader parses from the start to preserve entry indexes. Slimetrail keeps the last N entries
of the selected kinds in memory. Transient enumeration or parse inconsistencies retry up to six
times with short backoff. Exhausting those retries returns `source_unavailable` without data.

Antigravity, Cursor, Devin and OpenCode use a private `proc-*` directory under
`Context::scratch_dir`. The CLI sets it to `slimetrail-tail-<euid>` under `TMPDIR`. Each call can
sweep abandoned copies there. The scratch directory must belong to Slimetrail alone and pass the
same source-overlap check as an index.

## Append mode

Plain Claude, Codex, Droid and Pi JSONL supports append checkpoints. `sources.state` wraps a
Slugline `AppendState`, a database content hash or the [reader number of a partial Antigravity
session](#partial-sessions-of-an-older-reader) in a versioned envelope. The checkpoint stores
the byte offset through the last newline, line and entry counts, malformed-line count, session
metadata, file identity, companion fingerprint and SHA-256 digests of 1 MiB chunks. It also
tracks whether any prefix bytes still need a full check. A zero-byte, undecodable or outdated
checkpoint starts a fresh read.

Slimetrail pairs `AppendState::options` with `AppendObserver::resume` from the same checkpoint.
Slugline checks the header before verifying the prefix. A missing or late header can require a
scan of the entire file. A header first appearing beyond the checkpoint rejects the resume because
it can change earlier entry origins. File replacement, truncation, changed Droid settings or a
digest mismatch also trigger a full read.

- `PrefixCheck::Ends` applies to search and query refreshes. It hashes the first chunk and the
  chunks overlapping the last MiB. This checks up to 2 MiB in full and hashes at most 3 MiB
  overall. The byte estimate covers hashing alone. An edit confined to the unchecked middle of
  a longer prefix can survive until an explicit index run.
- `PrefixCheck::Whole` applies to `slimetrail index` and resumes for `read` and `entries`. An
  explicit index run also rechecks earlier spot checks even if the fingerprint is unchanged.

A successful resume keeps entries below the checkpoint count and replaces the provisional suffix
and native title. Slimetrail commits the new state with the rows. A valid final line without a
newline can appear in results and is reread on resume. An invalid line ending in a newline counts
as malformed immediately. In a plain file modified less than 10 minutes before `Context.now_ms`,
an invalid final line without a newline triggers a recheck without a diagnostic. After that it
counts as malformed. Codex title lookup runs after the checkpoint, so a rename can resume with no
new transcript bytes. Compressed Codex rollouts, Cursor and Antigravity use full reads when changed.

## Generations and visibility

Each agent's refresh generation is bumped and persisted as incomplete before source changes commit.
A discovery that fails outright normally leaves the generation and visible sources untouched and
records the failure diagnostics with status incomplete. With Antigravity refs listed, a failed
Antigravity discovery publishes an empty incomplete generation. A source is visible when its status is fresh
or partial and its generation is at least its agent's last published generation, so a killed run
never hides the rows it already replaced. A normal read comes after the process's own refresh (or a
coalesced one) and therefore sees one published generation. A stale read, which is always exit 1,
may also see sources that another live run has already replaced. Only complete discovery permits
deletion of missing sources. When enumeration is incomplete, fresh and partial sources not seen in
the run whose generation is at least the published one are moved up to the new generation at the end
of the agent's run, so a source a partial inventory omitted stays visible. With Antigravity refs
on the list, only sources seen in discovery advance to the new generation. If the build limit
defers Antigravity, indexed reads check its observed session IDs as well as the stored policy and
parents. A restart refreshes again
before querying, so interrupted ingestion does not silently present mixed generations as complete.
Slugline receives cache metadata through `DiscoveryLookup`. Slimetrail alone opens the index.

## Index storage and search

The current file is `index-v10.sqlite3`, created with `auto_vacuum=INCREMENTAL` before any table and
kept in WAL mode, so the `-wal` and `-shm` sidecars sit beside it. Every connection uses
`synchronous=NORMAL` (corruption-safe in WAL, and the index is disposable), `foreign_keys=ON`,
`secure_delete=ON`, a 64 MiB `journal_size_limit` and a 30 s busy timeout. `secure_delete=ON`
zeroes deleted content on both b-tree pages and freed overflow/freelist pages, and every
refresh that writes ends with `PRAGMA incremental_vacuum`, which removes free pages from the file,
so deleted transcript text does not linger in the database file's free pages or reused overflow
page tails. Deleted postings do linger in the FTS5 segments until SQLite merges them.

Version 10 rebuilds the cache from native stores for Slugline's entry origins, automation flags,
titles and parent links. It adds `entries.origin`, `sources.policy`, and the additive `policies`
and `secure_writes` tables since v8. `policies` is created lazily with `CREATE TABLE IF NOT EXISTS`
in `schema::open` and `scrub::remove_listed` (seeded from `exclusions.json` when upgrading an existing v10
index) and checked via `sqlite_schema` on read-only opens, avoiding a `VERSION` or `LAYOUT` bump
while remaining safe with earlier v10 binaries: the oldest binaries ignore `policies` and match
`sources.policy` strictly, later ones also accept a list that the active one covers, and this version
accepts any list whose preimage matches its SHA-256 hash. A reused row is stamped with the
active list and holds what a read under it would store, so every version can rely on the value. [One
exception](#reuse-under-another-list) concerns the parent of archived copies. Likewise,
`secure_writes` records the `refresh_seq` of the last write performed under `secure_delete=ON`
without breaking older v10 binaries (with a `secure_writes_rebuild` trigger clearing it on any
`settings.coverage_pending` update, covering older-binary coverage rebuilds that exit before
`refresh_seq` advances); if an older binary writes to the index, `settings.refresh_seq` moves ahead
of `secure_writes` (or `secure_writes` is cleared), so the next clearing copies the file once before
in-place clearing resumes. An older binary can also stop while it clears sessions, before
`refresh_seq` advances. The `secure_writes_guard` trigger covers that: it empties `secure_writes` when
a connection without `secure_delete=ON` updates `refresh_runs`, which those binaries do first. The
additive `conversation_links` table, created in the same two places as `policies`, is unknown to
earlier v10 binaries. Its triggers remove the links of a session they add, change or delete, and this
version checks every row itself before it reports an index as clear. The additive `pending_drops` table
holds at most one row and is made void by any write that does not know it, because it names the
`refresh_seq` and the exact text of `exclusions.json`. The additive `policy_matches` table records,
per `(namespace, policy)`, the subset of exclusions that matched during a complete Antigravity
inventory; triggers delete the row whenever an Antigravity `sources` row is inserted or updated
under that `(namespace, policy)` or its `policies` row is deleted, so writes from older builds fall
back to the full list in `policies`.
The JSON protocol uses version 1. Schema,
reader and search normalization changes that alter existing stored data require a new index
version.

Within a version, `PRAGMA application_id` marks the table layout. An index with the current version
and an older layout is deleted at open and rebuilt once the process acquires the exclusive lifecycle
lock. Commands fail with exit 2 if that layout is still present when they try to read it. The
non-versioned `lifecycle.lock` covers all versions. Slimetrail keeps an older index until v10 holds a
visible published session and a later open acquires the exclusive lock. Pruning removes only exact
recognized older index filenames, with sidecars removed before their database. Newer versions are
preserved, except when [excluded sessions](#excluded-sessions) are cleared.

Entries hold normalized text, origin and automation. Slugline's `Searchable` marks ordinary text,
tool results and duplicates such as Claude's `toolUseResult` repeating a `tool_result`. A tool
result's text is stored in two columns at every coverage. `text` holds the prefix and `text_tail`
holds the last 2 KB, with `tail_start` recording the split. Reads concatenate them.
`src/index/coverage.rs::searchable_start` selects the searchable slice. A search document stores
its offset `text_start` and whether it contains a NUL. Only native titles get their own search
document. A coverage rebuild decodes stored session metadata to recreate those documents.

The contentless FTS5 table (`content=''`, `contentless_delete=1`) holds trigram postings over
folded text. A delete trigger removes postings for deleted search documents, including cascades.
`verify_integrity` checks SQLite integrity, foreign keys, FTS5 and document counts. It samples up
to 100 documents by `document_id` to check the NUL flag, tail split and first searchable trigram.
The document child-key index includes entry index, avoiding growing per-session scans during
deferred foreign-key checks.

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
sessions. Incomplete inventories retain unseen indexed sessions with a diagnostic. With Antigravity
refs listed, live search and exact reads withhold unseen Antigravity sessions. New or replaced
sessions are parsed through the native readers. Verified appends retain indexed entries below the
checkpoint, replace the native title, and rescan the remaining entries. All paths share matching
and coverage. Admission uses the merged indexed prefix, live tail and current native
title. Ranked search reduces complete live hits to the requested top N as sessions finish. Appended
sessions retain counts and bounded snippets until their indexed prefix is merged.

The CLI and Query-mode API resolve an exact ref against the selected agent's full inventory.
`read` and `entries` reuse current indexed sessions. They stage changed entries privately and
validate them before delivery. A read window passes inclusive ordinal bounds through this same
visitor. SQLite selects the bounded rows. A live parse validates every emitted ordinal and reaches
its final status, staging only entries in range. An append clips its verified indexed prefix and
stages the in-range tail in the same order. Coverage diagnostics describe the whole source. The
renderer applies the mode after the bounds and counts characters only in what it renders. Anchor
presence and visibility are checked separately from source completeness.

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

SQLite can create or modify sidecars even with `mode=ro`. Slugline opens only private copies through
SQLite. Its `sources::sqlite` captures the DB, WAL, SHM and rollback journal metadata and copies
the DB and any WAL from retained handles. On macOS it clones each file where the filesystem allows
it, and otherwise streams the contents. The copy must match the captured length. Slugline checks
both paths and handles for replacement or churn and retries once on failure. It leaves SHM contents
behind and rejects nonempty rollback journals.

Snapshots live in private 0700 directories under the session's staging directory, with 0600 files.
Slugline opens the copy read-write for WAL recovery with `trusted_schema=OFF` and then enables
`query_only`. Sessions from the same database can share a snapshot. The last handle releases the
copy. Startup sweeps abandoned staging in the index directory. `tail` uses its own scratch space.

A snapshot relies on stable file metadata throughout the copy. A continuously changing source
can remain unavailable.

## Database change keys

Antigravity opens each changed conversation database from its own private snapshot and streams
its `steps` rows in index order. With exclusions, discovery can also snapshot an unlisted database
to check its parent links. Native rows establish membership, status and text. The reader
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
that column exists. A listed child restricts node counts and hashes to the main chain and visible
siblings, including their compaction history.

The source fingerprint is the SHA-256 of the change key. Each parse also stores a content hash
in `sources.state`, covering the columns read for the selected nodes, the `sessions` row and, for
a child, its head row. Query refreshes trust the change key. `slimetrail index` also recomputes
the content hash of every session it would otherwise reuse and reparses any whose hash differs.
This catches in-place edits that leave the change key unchanged.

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
