# Codex

**Store.** Session rollouts under `~/.codex/sessions` (or `CODEX_SESSIONS_DIR`,
`CODEX_HOME/sessions`), native archived sessions under `CODEX_HOME/archived_sessions`, and a title
index `session_index.jsonl`.

**Compressed rollouts.** Codex compresses idle rollouts to `<name>.jsonl.zst`. Slimetrail decodes
every zstd frame while reading. When a plain `<name>.jsonl` sits beside one, the plain file is the
session and the compressed copy is ignored. A rollout decompressed during a refresh is reread from
its plain file. Compressed rollouts are always reparsed in full.

**Read.** Header identity, message, tool and reasoning records, native and ringleader-archived
rollouts.

**Format marker.** `session_meta`.

**Identity.** A child session's ID is distinct from its parent's `session_id`.

**Titles.** Title records in `session_index.jsonl` are applied on every parse; a later record for
the same session wins, including an empty title. A rename invalidates only the renamed session, and
a new thread appended to the index leaves the others cached. An unreadable title index is reported
once per refresh as `source_unavailable`, and malformed title records once as `malformed_metadata`;
sessions keep their earlier titles meanwhile. A title index that ends in a line still being written
makes every Codex session parsed meanwhile reread on the next refresh.

**Tool payloads.** Non-string tool arguments and results render as deterministic, insertion-order
JSON, not Python `repr`; string payloads stay strings.

**Exclusion list.** A rollout and its `.jsonl.zst` copy count as one path. A listed title index is
treated as missing. A child thread's file name does not contain its root's ID, so it has to be listed
itself.

**Tests.** Tests override `CODEX_HOME` as well as the sessions directory, so native archive lookup
cannot reach a real store.

**Evidence.** Synthetic fixtures generated from the check-agent-logs reader; see
[overview](overview.md#how-the-evidence-was-established).
