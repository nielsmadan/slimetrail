# Cursor

**Store.** JSONL transcripts under `agent-transcripts` in `~/.cursor/projects` or
`CURSOR_DATA_DIR/projects`. Chat folders under `~/.cursor/chats`, `CURSOR_CONFIG_DIR/chats` or
`XDG_CONFIG_HOME/cursor/chats` can contain `meta.json` and `store.db`.

**Read.** The transcript's file stem is its ID. Slugline finds chat folders even when only
`store.db` is present. For an archived transcript, it uses the chat folder beside the transcript
with the same stem.

**Format marker.** Untyped records with a top-level `role` and a `message` object.

**Not read.**

- Legacy role-delimited `.txt` transcripts produce an `unsupported_transcript` diagnostic and an
  incomplete result.
- Protobuf message blobs in `store.db` are not decoded.
- Missing tool output is not reconstructed; tool output comes from the JSONL records.

**Metadata.** The title comes from the chat's `meta.json`, then the name in `store.db`, then an
eligible prompt. A child uses its parent's workspace when available. If the parent's `meta.json`
is missing, a valid child file can supply the working directory. Missing required metadata
produces `metadata_unavailable`. Slimetrail rechecks an unreadable database on the next refresh.

**Entries.** User text can split into an automated reminder and a separate message. The split
can change search locations and prompt counts.

**Rereads.** Changed transcripts are reparsed in full. The last entry can use `updatedAtMs`
from metadata as a fallback timestamp. Slugline checks the transcript and its chat dependencies
for changes and reads `store.db` through a private snapshot.

**Exclusion list.** A session is left out when its transcript, its own or its parent's chat directory
or `meta.json`, or its `store.db` (or a sidecar of it) is listed. An archived
transcript goes by the chat directory named after it.

**Timeline.** Child sessions with parent provenance or under a `subagents` path are excluded from
timeline spans, matching the check-agent-logs reference.

**Evidence.** Synthetic fixtures generated from the check-agent-logs reader; see
[overview](overview.md#how-the-evidence-was-established).
