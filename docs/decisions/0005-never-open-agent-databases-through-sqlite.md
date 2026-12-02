# 0005 — Never open an agent's database through SQLite

**Status:** accepted

**Recorded:** 2026-12-01, from the November 2026 design

## Context

Cursor and Devin keep session data in SQLite databases that the agent may be writing at the same
time. Opening such a database through SQLite, even with `mode=ro`, can create or modify its WAL, SHM
or journal sidecars. The earlier ringleader SQLite readers did this and are not a safety template.

## Decision

Read agent databases only through private copies. Capture the identities and timestamps of the
database and its sidecars, copy the database and WAL into a private 0700 staging directory, reject
the copy if anything changed during it, and open only the copy with SQLite. Never copy the source
SHM. Reject a nonempty rollback journal rather than attempt recovery.

## Consequences

- Slimetrail never mutates a store, even its sidecars.
- The copy is metadata-validated quiescence, not an atomic OS snapshot or protection against forged
  metadata; a database that changes continuously can stay unavailable.
- Each refresh pays for a copy, made cheap by APFS clones and Linux reflinks where available.
- Mechanics are in [private SQLite snapshots](../architecture.md#private-sqlite-snapshots).
