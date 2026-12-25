# Devin

**Store.** The Devin CLI keeps every session in one SQLite database,
`~/.local/share/devin/cli/sessions.db` (or `DEVIN_SESSIONS_DIR/cli/sessions.db`,
`XDG_DATA_HOME/devin/cli/sessions.db`). Slimetrail reads it only through a [private
snapshot](../architecture.md#private-sqlite-snapshots).

**Tables read.** `sessions`, `message_nodes` and `subagent_heads`.

**Read.**

- The live chain from the session's `main_chain_id`, plus history that compaction moved off it.
- Subagent chains, as child sessions `devin:ID/AGENT`.
- `/fork` copies, as independent sessions without `parent_ref`. Shared history matches in both, and
  its human prompts count in both sessions' timeline spans.

**Not read.**

- System prompt, rules and skill-listing nodes.
- Reverted turns and superseded node copies.
- End-of-session ATIF `transcripts/`, Devin Desktop's `cli-next/` store, and
  `DEVIN_SESSION_STORE=files`.

**Change detection.** A query refresh reparses a session only when its change key changes: the
session's `message_nodes` row count, maximum `node_id` and maximum `rowid`, plus its `sessions` row
(title, working directory, creation time, `last_activity_at`, `main_chain_id`). A subagent child
adds its `subagent_heads` `chain_node_id` and, when the column exists, `updated_at`. An in-place
edit that keeps the key unchanged is picked up only by `slimetrail index`, which also compares a
content hash of every row the parse reads.

**Inventory.** Every refresh snapshots the database and enumerates its sessions, even when nothing
changed, because cached sessions alone cannot prove the inventory is complete.

**Exclusion list.** A listed session takes its subagents with it, because their messages sit among
its rows. For a listed subagent, only the nodes on the other chains, followed through
`summarized_from`, are read.

**Timeline.** Subagent child sessions are excluded from timeline spans, because their activity
happens inside the parent session.

**Evidence.** No reference reader exists. Expected entries in `tests/readers_devin.rs` were
hand-written from probe sessions of Devin CLI 3000.14.
