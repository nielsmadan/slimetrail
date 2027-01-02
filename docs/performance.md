# Performance

The target for an ordinary warm literal search is a first useful hit within two seconds. Search
latency includes process startup, source discovery, database snapshots, parsing changed data,
matching and output. Persistent indexing can proceed in another process. A warm index avoids
unchanged transcript parsing, but does not avoid source enumeration or all database copying.

On 2026-11-30, a synthetic corpus of 1.85 million messages returned all three freshly written
records in 20 out of 20 searches with the index writer locked. Median time to complete JSON was 0.39
s, p95 was 0.59 s, and the slowest search took 1.08 s. Starting with an empty index, interactive
search showed a fresh match after 2.73 s and completed in 6.13 s. [Hybrid search
measurements](tests/search-performance/runs/2026-11-30-hybrid-synthetic.md)

On 2026-11-24, index v3 cold builds across seven agents, including OpenCode, took about 697 seconds
in total with compact coverage and produced 15.3 GB of index. With full coverage they took about
1,942 seconds and produced 27.4 GB. These totals sum separate invocations on one 19.2 GB real
corpus. Claude (14.3 GB of source, 10,835 sessions) took 457 seconds compact and 1,022 seconds full.
Codex (3.5 GB) took 204 and 791 seconds, with the full timing drawn from the standard run because
the later per-agent measurement hit the driver deadline. Compact builds ran 2.2–4.8 × faster on the
JSONL stores with many tool results, and their indexes were 36–54 % smaller. Warm refreshes of the
largest store took about 0.6 seconds. ASCII searches over Claude's 1.26 million entries took 5.3
seconds compact and 7.5 seconds full, and regex and fallback scans took about 9.5–9.7 seconds. This
was a stress case measured on one Apple M1 Max. The recorded build predates separately stored
tool-result tails, `secure_delete=FAST` with incremental vacuum, chunked append verification and the
removal of OpenCode. [2026-11-24 real per-agent
measurements](tests/search-performance/runs/2026-11-24-per-agent-real.md)

On 2026-11-16, the v2 all-agent cold build attempted to index 16.2 GB of source across six agents
and hit its 900-second deadline. [2026-11-16 final real all-agent
attempt](tests/search-performance/runs/2026-11-16-final-real-all.md)

On one large real corpus (18,483 sessions, 1.85 million search documents), the 2026-11-28 run of
streaming search on index v5 brought literal searches from 55–97 seconds before the first output
down to 1.7–12.3 seconds. A query matching about 740,000 documents printed its first newest-first
block after 2.9–4.9 seconds, but still took 24–28 seconds ranked or as JSON. Regex searches still
scan every in-scope session. The all-agent cold build took 1,498.6 seconds. [2026-11-28 streaming
search measurements](tests/search-performance/runs/2026-11-28-streaming-v5-real.md)

The 2026-11-24 synthetic run used 350 sessions across seven agents, with reasoning and tool results.
It took 4.766 seconds cold compact and 9.014 seconds full, with 0.14-second warm refreshes and
0.14–0.38-second queries. Each historical run reflects its own binary and workload. [2026-11-24
synthetic per-agent measurements](tests/search-performance/runs/2026-11-24-per-agent-synthetic.md),
[recorded runs](tests/search-performance/README.md#recorded-runs)

## What determines cost

ASCII literals of at least three characters use FTS5 trigrams over the folded text, plus
NUL-containing documents. Since v5, non-ASCII documents are no longer added to case-insensitive
candidates. Short/non-ASCII literals and regexes scan the searchable slice of each eligible indexed
document, reading only the stored 2 KB tail of a tool result under compact coverage.

In the 2026-11-16 v2 synthetic run (six agents, messages only), 6,000 of 60,200 search documents
(9.97%) contained non-ASCII text and were eligible for the case-insensitive fallback union. Median
fallback queries took about 0.092–0.119 seconds longer than the ASCII query. In the Pi/OpenCode real
subset, 24.22% of documents contained non-ASCII text and median fallback queries took about
0.004–0.019 seconds longer. These end-to-end comparisons include different match sets and
uncontrolled variance. [2026-11-16 final synthetic
run](tests/search-performance/runs/2026-11-16-final-synthetic.md), [2026-11-16 final real
subset](tests/search-performance/runs/2026-11-16-final-real-subset.md)

A Devin or OpenCode refresh takes a private snapshot of the sessions database and enumerates it
even when all sessions can be reused. The benchmark's warm OpenCode inventory step runs
`slimetrail index`, so it includes content verification as well as per-session change-key
aggregation. Cursor snapshots a chat database when a dependent chat needs refreshing and shares
the snapshot within the refresh. Unchanged dependencies allow Cursor to skip snapshotting.
Antigravity reads its shared summary database and workspace metadata once during discovery.
Only changed conversations need individual database snapshots and transcript scans. The reader
keeps transcript offsets in memory and loads records as their native steps are processed.

A growing plain Claude, Codex, Droid or Pi transcript can resume at the last indexed newline.
Slugline checks the header first. A late or missing header can require a full scan. A query hashes
at most 3 MiB of the indexed prefix, covering the first 1 MiB chunk and the chunks overlapping its
last 1 MiB. `slimetrail index` hashes the whole prefix on resume. The estimate counts bytes hashed
separately from the appended text. Cursor transcripts, compressed Codex rollouts and rejected
checkpoints require a full read. An unchanged malformed file is reused with its stored diagnostics
and stays incomplete. After an update to a better Antigravity reader, its partial sessions are [read
once more](architecture.md#partial-sessions-of-an-older-reader). A source stored for recheck, such as a final line being written or an unreadable
Codex title index or Cursor database, is reread on every refresh. A warm run over live or unhealthy
stores may therefore still parse data. Queries sharing one index read concurrently. Refreshes
serialize under an exclusive writer lock, and synchronous query commands that wait more than 5 s for
it answer from the last published index with exit 1. Search reads a snapshot and reconciles live
sources without acquiring the writer lock. Output size, storage speed, source count, large
transcripts, concurrent writers and Unicode candidate fraction affect latency. [Append
verification](architecture.md#append-mode)

Index storage is original entry text, small search-document rows, FTS trigram postings for the
searchable text, and SQLite overhead. No normalized copy of the searchable text is kept. Compact
coverage also omits postings for reasoning and for tool results beyond their last 2 KB. On the
2026-11-24 real corpus the index was 0.09–1.45 × each store's source bytes in compact and 0.09–3.15
× in full. Cursor and Devin were at the low end because their databases hold more than transcript
text. Every refresh that writes ends with an incremental vacuum, so space freed by reparsed or
removed sessions goes back to the filesystem. Check disk capacity before indexing real stores.
Deleting a stopped index recovers the space and requires a cold rebuild. [2026-11-24 real per-agent
measurements](tests/search-performance/runs/2026-11-24-per-agent-real.md)

## Clearing excluded sessions

[Clearing listed sessions](user/excluding.md#remove-text-that-is-already-indexed) has up to three
long parts. Merging the postings grows with the full-text index and runs only if it holds deleted
rows. The posting check reads the whole full-text index once, when entries were added or a listed
session was removed. Copying the file runs for `forget`, and once after an older release wrote to the
index.

Single runs on synthetic indexes, before and after clearing in parts (2026-12-30):

| Index | Case | One transaction | In parts |
|---|---|---:|---:|
| 3.3 GB | entries added, none matches | 127 s | 15 s |
| 3.3 GB | entries added, one session matches | 133 s | 41 s |
| 3.3 GB | an unrelated session was deleted | 45 s | 31–51 s |
| 11.6 GB | entries added, none matches | 450 s | 50 s |
| 11.6 GB | entries added, one session matches | not measured | 149–157 s |
| 11.6 GB | an unrelated session was deleted | 139 s | 147 s |
| 11.6 GB | `forget` again (a copy) | not measured | 31 s |

**Clearing after an unrelated session was deleted can take longer than before:** 6 % at 11.6 GB, and
about 40 % in one comparison at 3.3 GB. Merging in parts writes more than one `optimize` does. In
exchange, a stopped command loses about a second of merging, and commands that need no clearing
themselves can use the index meanwhile.

At 11.6 GB, beside a run whose added entries matched nothing, another process with the earlier list
waited at most 6 s to read and 51 s to write. When a listed session is removed, every command with a
list waits until the index is clear: 187 s beside a reader and a writer. Commands that were always
stopped after 60 s cleared the index in three attempts and 161 s without the background process.

The posting check and the copy start again after a stop. The merge needs transient free space for the
new segment, up to roughly 2–3 × the full-text index, and a copy needs room for a second index.
`PRAGMA secure_delete=ON` zeroes freed pages: building a synthetic 550 MiB index took ~16.6 s with it
and ~14.1 s without. Deleting an unlisted file-backed session under an ID-only list needs no clearing.

### Queries while a deleted session is cleared

Runs on a synthetic index of 3.4 GB, with a path on the list and one of 170 sessions deleted
(2026-12-31). "Before" waits for the clearing, "after" answers and leaves it to a background process.
The loops send `search`, `sessions` and `tail` one after the other without a pause. "After" with loops
ran twice, every other case once.

| Case | Query that notices it | Later queries, median | Later queries, longest | Index clear after |
|---|---:|---:|---:|---:|
| before, no other queries | failed after 241 s | | | 731 s |
| after, no other queries | 3.4 s | | | 503 s |
| before, 3 loops | failed after 242 s | 0.09 s | failed after 242 s | 340 s |
| after, 3 loops | 0.6 s, 1.0 s | 0.21 s, 0.12 s | 6.1 s, 4.7 s | 478 s, 225 s |
| after, 6 loops | 2.5 s, 0.9 s | 0.30 s, 0.20 s | 23.7 s, 11.3 s | 274 s, 521 s |
| after, 60 transcripts changed | 1.3 s | 0.33 s | 0.8 s | 389 s |

The machine was busy with other work and its load varied from 10 to 47 on 18 cores, so the last column
compares only roughly, and all of it is slower than in the table above. The loops did not keep the
clearing from its end. Three queries of the loops waited for the clearing "before" and failed. The
longest waits of "after" come from a step that needs the index alone, and all commands of that moment
wait for it together.

At 11.4 GB without other queries, the query that noticed the deletion failed after 242 s before and took
0.3 s after. The clearing then took 1399 s. Loops of queries were not measured at that size. If the last
step grows with the index, the longest waits there would be about three times as long: 20 s beside 3
loops and 80 s beside 6. That is an extrapolation.

With 10,000 small sessions, `search`, `sessions` and `timeline` took 0.9–1.0 s, 1.0–1.4 s and 1.3–1.6 s
during a clearing, with up to 1,000 changed transcripts, and 0.6 s, 2.3 s and 2.4 s after it.

## Changing exclusion lists

After a change of the list, a run reads the sessions that come back and those whose stored content
the change could affect ([rules](architecture.md#reuse-under-another-list)). Before, every session
was read again as soon as an entry was gone.

Single runs on a synthetic 1 GB index of 400 Claude sessions, on a busy machine (2026-12-31):

| Change of the list | Before | | After | |
|---|---:|---:|---:|---:|
| 20 sessions → none | 1,139 s | 400 read | 17 s | 20 read |
| 20 sessions → 5 of them | 726 s | 395 read | 9 s | 15 read |
| two lists of 5 sessions taking turns, first turn | 794 s | 395 read | 89 s | 5 read |
| the same, later turns | 927 s | 395 read | 5–20 s | 5 read |

The load of the machine varied between the runs, so the numbers of sessions compare better than the
times. The turns include [clearing](#clearing-excluded-sessions) the sessions that the other list had
left visible.

## Matching with an exclusion list

A warm search over unchanged sessions with an exclusion list checks rows against the list during
`scrub::standing`, `visit_sessions`, `store::cache_with` and post-discovery filtering in
`inventory`. Sharing one `MultiMatcher` and `MatchCache` across those passes cuts
`MultiMatcher` constructions from 19 to 2 on a default single-store index (when no unmatched path
entries remain) and reuses the `scrub`
pass's `(SessionKey, dependencies)` results when the stored root identities match (3,585 of 4,780
calls hit the cache on 1,195 visible sessions).

Interleaved median times for warm `search --scope all --max-snippets 0 --max-results 5` over
synthetic canonical-path stores with unchanged indexes (2027-01-02; load average ~4; 5 runs at
1,200 sessions, 3 runs at 5,000 sessions before moving scope checks to matcher construction):

| Agent | Sessions | List | Before | After |
|---|---:|---|---:|---:|
| Antigravity | 1,200 | none | 78.8 ms | 76.4 ms |
| Antigravity | 1,200 | 5 IDs | 502.4 ms | 269.9 ms |
| Antigravity | 1,200 | 50 IDs | 520.2 ms | 291.7 ms |
| Antigravity | 1,200 | 5 paths | 1,329.7 ms | 527.0 ms |
| Antigravity | 1,200 | 50 paths | 1,322.6 ms | 516.2 ms |
| Antigravity | 5,000 | none | 292.7 ms | 291.3 ms |
| Antigravity | 5,000 | 5 IDs | 2,003.4 ms | 1,106.9 ms |
| Antigravity | 5,000 | 50 IDs | 2,127.4 ms | 1,221.5 ms |
| Antigravity | 5,000 | 5 paths | 6,614.3 ms | 2,550.6 ms |
| Antigravity | 5,000 | 50 paths | 5,631.4 ms | 2,227.3 ms |
| Claude | 1,200 | none | 21.2 ms | 21.8 ms |
| Claude | 1,200 | 5 IDs | 51.4 ms | 36.3 ms |
| Claude | 1,200 | 50 IDs | 52.6 ms | 36.2 ms |
| Claude | 1,200 | 5 paths | 46.4 ms | 36.2 ms |
| Claude | 1,200 | 50 paths | 50.2 ms | 39.7 ms |
| Claude | 5,000 | none | 63.3 ms | 63.6 ms |
| Claude | 5,000 | 5 IDs | 147.4 ms | 107.5 ms |
| Claude | 5,000 | 50 IDs | 172.7 ms | 125.6 ms |
| Claude | 5,000 | 5 paths | 161.9 ms | 126.9 ms |
| Claude | 5,000 | 50 paths | 158.8 ms | 139.8 ms |

What remains on Antigravity is the single `scrub::standing` matching pass (about 76 ms for 5 IDs
and 273 ms for 5 paths at 1,200 sessions, dominated by `lstat` and companion checks inside
Slugline's `ExclusionMatcher`) and Slugline's discovery pass (about 166 ms for 5 IDs and 206 ms
for 5 paths, compared with ~83 ms without a list).

Passing the caller's `matcher_roots` into `scrub::ensure`'s `Standing::Clear` check when their
`source_identity` matches `meta.roots` (while keeping literal root equality plus current-identity
checks in `MatchCache`), and resolving `MultiMatcher::antigravity_store` by `source_identity`
through a pass-local `StoreResolver`, restores the cache handoff and per-store lookup for
symlinked store roots. Median warm search times on 1,200 synthetic Antigravity sessions
(2027-01-02; separate corpus and run from the table above; 5 runs after 2 warmups; sibling symlink
inside `mktemp -d`; `none` reflects lower background load on the final run):

| Root | List | Before | After |
|---|---|---:|---:|
| canonical | none | 116.0 ms | 101.1 ms |
| canonical | 5 IDs | 423.0 ms | 364.5 ms |
| canonical | 5 paths | 1,157.6 ms | 1,012.8 ms |
| symlinked | none | 178.7 ms | 139.3 ms |
| symlinked | 5 IDs | 887.7 ms | 557.3 ms |
| symlinked | 5 paths | 2,772.3 ms | 1,588.3 ms |

Updating to Slugline 0.10.1 adds `matching_path` caching inside `ExclusionMatcher`. Interleaved
median warm search times on 1,200 synthetic Antigravity sessions (2027-01-02; 5 runs after 2
warmups; canonical root):

| List | Slugline 0.10.0 | Slugline 0.10.1 |
|---|---:|---:|
| none | 60.2 ms | 60.6 ms |
| 5 IDs | 379.6 ms | 330.8 ms |
| 5 paths | 759.0 ms | 560.8 ms |

## Build estimates

Before a synchronous query refreshes, it estimates each selected agent's pending work, and a size
gate decides which agents build inline. A full parse counts each source dependency's file size. For
shared files such as Devin, OpenCode and Cursor databases, the estimate divides the bytes across
the sessions that use them. An appended transcript counts its new tail and the prefix chunks it
hashes (at most 3 MiB for a query, the whole prefix for `slimetrail index`). Estimated time divides
parsed bytes by the agent's rate for the coverage and adds 2 ms per session. Hashing adds the
checked bytes divided by 1,000,000 bytes/ms. The gate uses the projection for the index's coverage.
Log size in
`index_required` and the prompt count only bytes still to be parsed, so an appended transcript
contributes its tail. Projected index size multiplies those bytes by the agent's index-to-source
ratio. The estimates describe a refresh at the index's current coverage. [JSON
output](user/json.md#partial-results)

The default rates and ratios in `src/index/estimate.rs` come from the [2026-11-24 per-agent
run](tests/search-performance/runs/2026-11-24-per-agent-real.md) and, for OpenCode, the [2026-12-02
OpenCode 2.x run](tests/search-performance/runs/2026-12-02-opencode-per-agent-real.md), both on one
Apple M1 Max. Antigravity initially uses Codex's conservative rates and index ratios. Rates range
from 4,500 bytes/ms (Codex and Antigravity, full) to 238,000 bytes/ms
(Cursor). After each agent's refresh, the index adds the bytes its successful source ingests parsed
(excluding hashed prefixes, but the whole transcript when a rejected append resume fell back to a
full parse) and the summed wall time of those ingests (parse and write, less the estimated prefix
hashing) to its `throughput` table under the coverage the ingest ran at; time is kept in
microseconds. Reused sources and per-refresh overhead are not timed, and a refresh that parsed less
than 1 MiB for an agent records nothing, because small tails are dominated by noise. Once an agent
has 64 MiB of observations at a coverage, its learned rate replaces the default for that coverage.
The other coverage keeps its default until it has its own 64 MiB. Estimates are therefore
machine-specific after first use, and only coarse before it.

## Scope of evidence

The benchmark records individual samples and medians, with a fresh index for cold measurement and
one discarded warmup before each query series. "Cold" means no slimetrail index, not a flushed OS
filesystem cache. It runs one CLI process at a time; no throughput or concurrent-load claim is made.
Cold and changed-source cases are single observations. Warm samples include refresh, and query
stdout goes directly to the null device with snippets disabled.

See [recorded runs](tests/search-performance/README.md#recorded-runs) for real-store coverage and
any timeouts. Real-store metadata dimensions can include companion/unsupported files and are not a
count of parsed sessions. Real measurements never modify source files, never open original DBs
through benchmark SQLite code, and never retain source-containing benchmark indexes. Linux runtime
performance has not been established by this local macOS run.
