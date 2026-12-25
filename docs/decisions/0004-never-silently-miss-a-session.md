# 0004 — Never silently miss a session

**Status:** accepted

**Recorded:** 2026-12-01, from the November 2026 first-indexing revision

## Context

A cold index build over a large real history took many minutes. Making the first query fast tempted
designs that quietly return less than the user asked for.

## Decision

A session the user remembers must never be silently missing from an exit-0 result. Every limit on
coverage either makes the response incomplete (exit 1) or, for the deliberate `compact` coverage
preset, carries an informational diagnostic.

Keep synchronous refresh and make it cheap and honest:

- **Keep warm.** Trusted private snapshots, append-only transcript parsing, per-session Devin change
  keys, and concurrent readers with one writer.
- **Index less.** Stored text separate from searchable text, with one index-wide coverage.
- **Gate builds explicitly.** Estimate each agent's pending work; build small jobs inline, prompt at
  a terminal for larger ones, and otherwise report `index_required`.

Rejected alternatives:

- Time-budgeted partial results, which miss sessions silently on first use.
- A detached background build, which agent sandboxes kill.
- A pure scan without an index, which does not work for database-backed stores.
- A JSONL hybrid scan, whose failure mode was silent exit-0 misses.

## Consequences

- Scripts see exit 1 with `index_required` instead of a fast empty answer, and must handle partial
  results.
- Defaults must hold for any mix of agents and any corpus size; a measurement of one local corpus is
  a labelled stress case, not a tuning target.
- Superseded in part by [0006](0006-search-reconciles-live-sources.md), which moved search from
  synchronous refresh to live source reconciliation with a background index update.
- Narrowed for single-session reads by [0007](0007-tail-reads-without-the-index.md): `tail`'s
  completeness covers the transcripts it reads.
- Sessions on an exclusion list are left out with an informational note
  ([0008](0008-scrub-excluded-sessions-by-rewriting-the-index.md)).
