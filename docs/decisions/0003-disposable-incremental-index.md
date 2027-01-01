# 0003 — Search through a disposable incremental SQLite index

**Status:** accepted

**Recorded:** 2026-12-01, from the November 2026 design

## Context

The readers being replaced searched raw files on every call. A September 2026 assessment measured a
3.5-second scan of a smaller corpus; by 2026-11-15 an all-agent search took minutes. These are
historical motivations, not slimetrail measurements; see [performance](../performance.md).

## Decision

Normalize sessions into a private SQLite index that can always be deleted and rebuilt from the
stores. Use FTS5 trigram candidates verified by literal or regex matching on the original text.
Fingerprint every source so unchanged sessions are reused and grown transcripts parse only their
tail. Leave fuzzy search, embeddings, a daemon and file watching out of scope.

## Consequences

- The index holds transcript text and must be private: 0700 directory, 0600 files, no symlinks, no
  overlap with stores.
- Parser, schema or search-normalization changes can require a new index version, and old versions
  are pruned only once the new one has published data.
- Amended on 2027-01-01: a Slugline update that reads more of partial Antigravity sessions raises a
  reader number stored with those rows instead of the index version. Only they are read again, older
  builds can keep sharing the index, and nobody waits for a full rebuild. This is safe only if the new
  reader returns the same for every session stored as complete, so check that before raising the number.
- Indexing costs time and disk on first use, which [0004](0004-never-silently-miss-a-session.md)
  bounds without hiding sessions.
- Superseded in part by [0006](0006-search-reconciles-live-sources.md), which moved search from
  synchronous refresh to live source reconciliation with a background index update.
