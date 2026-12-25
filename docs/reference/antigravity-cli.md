# Antigravity CLI

**Store.** Google Antigravity CLI (`agy`) keeps explicit conversations under
`~/.gemini/antigravity-cli`. Slimetrail accepts `ANTIGRAVITY_DATA_DIR` as an override of that base
folder. The agent selector and ref prefix are `antigravity`. The [conversation management
guide](https://antigravity.google/docs/cli/conversations) describes the CLI's conversation commands.
The separate desktop application uses its own store.

| Relative path | Purpose |
| --- | --- |
| `conversations/<id>.db` | Modern native trajectory, with one `steps` row per active step |
| `conversations/<id>.pb` | Older opaque trajectory |
| `brain/<id>/.system_generated/logs/transcript_full.jsonl` | Full transcript export |
| `brain/<id>/.system_generated/logs/transcript.jsonl` | Compact transcript export, with `truncated_fields` when content is clipped |
| `conversation_summaries.db` | Conversation inventory and summary metadata |
| `annotations/<id>.pbtxt` | Native title and archive overrides |
| `history.jsonl`, `cache/last_conversations.json` | Exact-ID workspace fallback |

**Identity and revision.** The conversation ID comes from the summary row or file/directory name.
The CLI has a separate root for implicit trajectories (`implicit/`) and offline compaction backups
(`conversations_precompact/`). Slimetrail indexes the explicit conversation inventory and reads
native SQLite through [private snapshots](../architecture.md#private-sqlite-snapshots).

The `steps` table identifies active step membership by `idx` and stores `step_type`, `status`,
`metadata`, `error_details`, `step_payload` and `step_format`. The observed native format is
protobuf wire encoding with `step_format=0`. JSONL records have `step_index`, `type`, `source`,
`status`, `created_at`, and optional `content`, `thinking`, `tool_calls`, `error` and
`truncated_fields`. Full exports can omit native steps. Native timestamps include nanoseconds.
Exports normally record only seconds. The compact writer inserts `<truncated N bytes>` on a
separate line between retained prefix and suffix text.

- Resume extends the same conversation. A fork has its own ID and a native copy of inherited
  steps, even when its JSONL starts at a later step. The CLI's `/compact` adds a checkpoint summary
  to the existing trajectory.
- `/rewind` removes active rows from the native DB while earlier JSONL can remain. Resumed turns
  can reuse the removed indices. Native rows establish the active trajectory. The reader decodes
  native content and uses matching exports for supplemental text. Supplementation requires a
  matching precise timestamp or corroboration between full and compact exports, using the step
  type, source, status, time and relevant native content. Ambiguous supplements yield incomplete
  coverage. Identical versions at the exports' timestamp precision have limited distinguishing
  information.
- An interrupted tool can have native status `CANCELED` even when its earlier export still says
  `RUNNING`. Native statuses observed were 2 (`RUNNING`), 3 (`DONE`), 6 (`CANCELED`) and 7
  (`ERROR`).

**Metadata.** `conversation_summaries` supplies `conversation_id`, `title`, `step_count`,
`workspace_uris`, `parent_conversation_id` and `last_modified_time`. `conversation_parents` can
supply an additional parent link, and `conversations_fts` has a metadata row with `chunk_index=-1`.
Annotation textproto `title` and `archived` override the summary/FTS values. Native titles can
change promptly while FTS still holds older values.

Workspace values are absolute local paths or percent-encoded local `file://` URIs. The reader uses
recorded summary workspace metadata and, when needed, the native `trajectory_metadata_blob`
workspace (row `id='main'`, URI fields `1.1` and `7`), exact conversation-ID history/cache mappings,
or the parent's recorded cwd. An exact
history/cache mapping must identify a single workspace. The reader reports malformed local paths.
There was no dependable recorded git branch or headless-vs-interactive distinction in the probed
metadata. Optional metadata files are bounded to 16 MiB per file and unreadable values produce
metadata diagnostics.

**Entries.** Explicit requests become human user messages. The native prompt is preserved, and
corroborated export wrappers such as `<ADDITIONAL_METADATA>` and `<USER_SETTINGS_CHANGE>` add
separate automated context entries. Planner responses provide assistant messages, reasoning and
structured tool calls. Separate model tool steps provide tool results, preserving recorded tool
names and recognized dedicated tool identities. A command together with its output is searched in
full under compact coverage. Checkpoints become automated `meta/compaction` entries, and system,
ephemeral and error text is preserved as metadata. Native `CONVERSATION_HISTORY` records had no
text in the observed exports. Every emitted entry receives a dense position and a
`step:<index>:<ordinal>` source ID.

The supported native step payloads use the following observed protobuf fields. Field paths are
relative to `step_payload`; metadata timestamp is `5.1.1` (seconds) and `5.1.2` (nanoseconds).
Recorded tool names are `5.4.2`. The reader also uses the corresponding separate metadata column.

| Step | Type number | Text or call fields |
| --- | ---: | --- |
| `USER_INPUT` | 14 | `19.2` |
| `PLANNER_RESPONSE` | 15 | `20.1`, `20.8`, reasoning `20.3`, repeated calls `20.7` |
| `GENERIC` | 132 | `140.2.1` |
| `RUN_COMMAND` | 21 | `28.2`, `28.21.1` |
| `VIEW_FILE` | 8 | `14.1`, `14.4` |
| `LIST_DIRECTORY` | 9 | `15.1`, `15.3.1` |
| `GREP_SEARCH` | 7 | `13.4.1`, `13.4.3`, `13.4.4` |
| `SEARCH_WEB` | 33 | `42.5` |
| `CODE_ACTION` | 5 | `10.1.1.4.6.2`, `10.2.1.8`, supplemented by matching exports |
| `ASK_QUESTION` | 138 | `154.1.1`, `154.1.4`, `154.1.2.1`, `154.1.2.2` |
| `CHECKPOINT` | 23 | `30.4`, `30.5` |
| `SYSTEM_MESSAGE` | 101 | `114.1`, `114.2.2`, `114.4.2`, `114.4.3`, `114.4.4` |
| `EPHEMERAL_MESSAGE` | 90 | `103.1` |
| `ERROR_MESSAGE` | 17 | `24.3.9`, `24.3.2` |
| `TOOL_ERROR`, `CONVERSATION_HISTORY` | 28, 98 | status/error metadata, empty history records |

**Coverage.** For opaque `.pb` conversations, available full and compact export records are
checked against the summary count, indices, versions and truncation markers. Gaps, duplicates,
conflicting versions and clipped-only content give `unsupported_transcript` and exit 1 while
retaining available text. Modern malformed or unsupported native records, mismatched step counts,
unavailable inventory and unverifiable supplemental text also produce incomplete results. Binary
media, implicit internal trajectories and duplicate backup trajectories are outside the searchable
explicit-conversation history.

**Change detection.** Discovery reads the summary snapshot and workspace metadata once.
Per-session fingerprints cover native DB/WAL and other sidecars, both exports, annotations and
resolved metadata. A changed conversation is reread in full. An unchanged session is reused.
Both live exports and native dependencies are checked for changes during parsing.

**Exclusion list.** Any listed file of a conversation hides it. A listed summary database, history or
cache file is treated as missing without a diagnostic; without the summary's step count, a legacy
transcript still reports that it cannot be verified.

**Timeline.** Native child conversations have a `parent_ref`, and every child entry is automated.
They remain searchable and are excluded from timeline spans. Independent forks retain their copied
history and their own top-level timeline activity.

**Evidence.** Verified on macOS with Antigravity CLI 1.6.1 on 2026-12-19. Before probes, the explicit
CLI inventory contained 83 conversations (78 modern SQLite, five legacy `.pb`). Comparison of the
native steps against exports found 54 native rows omitted from the full JSONL. Four marker-tagged
probe conversations exercised headless and interactive usage, resume, tool and reasoning output,
workspace URI escaping, fork, compaction, rename, rewind, interruption and archive. Five existing
child conversations established recorded parent links. The synthetic expected entries and coverage
checks live in `tests/readers_antigravity.rs` and `tests/fixtures/antigravity-entries.golden.json`.
No fixture contains a real conversation.

The final smoke run discovered all 87 explicit conversations, including the four probes. It
returned complete coverage for 81 modern conversations and partial coverage for one modern
conversation whose supplemental context had only a full, second-resolution export. The native
prompt remained readable. All five older `.pb` conversations reported partial coverage. Exact
reads of the four probes and five child conversations completed successfully, and a warm refresh
reused all 87 conversations.

Other implementations document parts of this layout, including [agentgrep's Antigravity CLI
backend](https://agentgrep.org/backends/antigravity-cli/), [agentsessions' transcript store](https://github.com/baum-ai/agentsessions/blob/main/antigravitytranscript/store.go),
and [ai_session_export's Antigravity reader](https://github.com/grapeot/ai_session_export/blob/main/src/ai_session_export/sources/antigravity.py).
