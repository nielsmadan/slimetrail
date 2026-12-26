# Codex

**Store.** Session rollouts under `~/.codex/sessions` (or `CODEX_SESSIONS_DIR`,
`CODEX_HOME/sessions`), native archived sessions under `CODEX_HOME/archived_sessions`, and a title
index `session_index.jsonl`.

**Compressed rollouts.** Codex compresses idle rollouts to `<name>.jsonl.zst`. Slimetrail decodes
every zstd frame while reading. When a plain `<name>.jsonl` sits beside one, the plain file is the
session and the compressed copy is ignored. A rollout decompressed during a refresh is reread from
its plain file. Compressed rollouts are always reparsed in full.

**Read.** Header identity, messages, tools and reasoning from live and archived rollouts.
User records beginning with `<environment_context>` or `<skill>` become automated metadata.
They remain searchable and the next eligible question can supply the derived title.

**Format marker.** `session_meta`.

**Identity.** The header identifies the thread. Parent links can come from `parent_thread_id`,
`forked_from_id`, spawn metadata or a distinct `session_id`. Spawned threads and execution
sessions carry automated entries.

**Titles.** The last `thread_name` in `session_index.jsonl` wins. A blank name clears the native
title. A rename invalidates only that session's cached title. An unreadable index produces
`source_unavailable` and unchanged sessions keep their earlier names. A changed rollout can
temporarily show a derived title. Slimetrail rechecks sessions parsed during the outage or while
the index ends in a partially written record. Malformed title records give one
`malformed_metadata` diagnostic per agent.

**Tools.** Function and custom tool calls include the name and arguments or input. Their outputs
are separate tool results. Structured payloads render as JSON in insertion order. Strings stay
literal.

**Exclusion list.** A rollout and its `.jsonl.zst` copy count as one path. A listed title index is
treated as missing. A child thread's file name does not contain its root's ID, so it has to be listed
itself.

**Tests.** Tests override `CODEX_HOME` as well as the sessions directory, so native archive lookup
cannot reach a real store.

**Evidence.** Synthetic fixtures generated from the check-agent-logs reader; see
[overview](overview.md#how-the-evidence-was-established).
