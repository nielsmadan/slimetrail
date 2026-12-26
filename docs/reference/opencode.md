# OpenCode

**Store.** OpenCode 2.x keeps sessions in `opencode.db` under `$XDG_DATA_HOME/opencode` (default
`~/.local/share/opencode`). An absolute `OPENCODE_DB` overrides the path; a relative value is
resolved inside that directory. Slimetrail reads only a [private database
snapshot](../architecture.md#private-sqlite-snapshots).

**Tables read.** `session_v2` and `session_message` identify the supported schema. The reader also
uses `session_part` when present. It reads legacy table presence and `kv` migration state only to
detect unfinished migration.

**Read.**

- Messages in sequence order. Assistant entries come from parts in ordinal order, followed by any
  inline legacy content. A tool part produces a call and, when output exists, a separate
  `tool_result`.
- System, synthetic and skill text and completed compaction summaries as automated metadata.
  Unknown message or part types with content also become automated metadata with the original type.
- Native titles except timestamped `New session - …` and `Child session - …` placeholders, which
  allow the first prompt to supply a derived title. Archive status comes from `time_archived`.
- Subagent sessions with a `parent_ref` and all entries marked automated. A child can split a
  reminder into metadata and use the following question for a derived title.
- Independent forks with copied history. Shared text matches in both sessions.

**Not read.**

- Rows at or after the target message of a pending revert. Idle records and agent, model and
  location switches do not become entries.
- Channel databases, attachments and media blobs.
- OpenCode 1.x data. A 1.x-only database or a missing database with a legacy `storage/` directory
  gives `unsupported_legacy_store`. An unfinished migration gives `migration_pending` and returns
  the available 2.x sessions. Start OpenCode 2 to migrate the store.

**Change detection.** Every refresh enumerates a snapshot for a complete inventory. Query
refreshes reparse only sessions whose [change key](../architecture.md#database-change-keys) changes;
`slimetrail index` also verifies content hashes to catch in-place edits that leave the key unchanged.

**Timeline.** Child sessions remain searchable but are excluded from timeline spans.

**Evidence.** The expected entries in `tests/readers_opencode.rs` are based on probe observations
of OpenCode 2.4.2 and 2.4.3. The [December 2, 2026 measurements](../tests/search-performance/runs/2026-12-02-opencode-per-agent-real.md)
record cold builds and warm refreshes on a 2.x store.
