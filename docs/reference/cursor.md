# Cursor

**Store.** JSONL transcripts under `agent-transcripts` in `~/.cursor/projects` (or
`CURSOR_DATA_DIR/projects`), with a companion `meta.json`, and per-chat `store.db` metadata under
`~/.cursor/chats` (or `CURSOR_CONFIG_DIR/chats`, `XDG_CONFIG_HOME/cursor/chats`).

**Read.** Transcript messages and tool records, title and cwd from `meta.json`, and chat metadata
from a private snapshot of `store.db`. A ringleader-archived transcript reads its metadata only from
the chat directory named after it (`<id>/meta.json`, `<id>/store.db`), so a Claude companion
directory is never mistaken for a Cursor chat.

**Format marker.** Untyped records with a top-level `role` and a `message` object.

**Not read.**

- Legacy role-delimited `.txt` transcripts produce an `unsupported_transcript` diagnostic and an
  incomplete result.
- Protobuf message blobs in `store.db` are not decoded.
- Missing tool output is not reconstructed; tool output comes from the JSONL records.

**Metadata.** Metadata failures are reported explicitly. An unreadable `store.db` makes the session
reread on every refresh until it is readable.

**Rereads.** Cursor transcripts are always reparsed in full: the last entry takes a fallback
timestamp from metadata, and `store.db` changes constantly. The live transcript is still checked for
changes during a parse even though the database is snapshotted.

**Exclusion list.** A session is left out when its transcript, its own or its parent's chat directory
or `meta.json`, or its `store.db` (or a sidecar of it) is listed. An archived
transcript goes by the chat directory named after it.

**Timeline.** Child sessions with parent provenance or under a `subagents` path are excluded from
timeline spans, matching the check-agent-logs reference.

**Evidence.** Synthetic fixtures generated from the check-agent-logs reader; see
[overview](overview.md#how-the-evidence-was-established).
