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
Slugline also finds conversations listed only in the summary database. The CLI has a separate root
for implicit trajectories (`implicit/`) and offline compaction backups (`conversations_precompact/`).
Slimetrail indexes the explicit conversation inventory and reads native SQLite through
[private snapshots](../architecture.md#private-sqlite-snapshots).

**Archive marker.** A JSONL record with `step_index`, `type` and a recognized `source` identifies an
Antigravity export. The archive uses the conversation directory in the native log layout or the
file stem as its ID.

The `steps` table or a compatible view identifies active step membership by `idx` and supplies
`step_type`, `status` and `step_payload`. Optional columns include `metadata`, `error_details`
and `step_format`. The observed native format is protobuf wire encoding with `step_format=0`.
JSONL records have `step_index`, `type`, `source`, `status`, `created_at` and optional `content`,
`thinking`, `tool_calls`, `error` and `truncated_fields`. Full exports can omit native steps.
Native timestamps include nanoseconds.
Exports normally record only seconds. The compact writer inserts `<truncated N bytes>` on a
separate line between retained prefix and suffix text.

- Resume extends the same conversation. A fork has its own ID and a native copy of inherited
  steps, even when its JSONL starts at a later step. The CLI's `/compact` adds a checkpoint summary
  to the existing trajectory.
- `/rewind` removes native steps and can leave earlier exports behind. Resumed turns can reuse
  the same indices. Native rows establish membership. Supplemental text must match the step and
  its content, with an exact timestamp or agreement between the two exports. Ambiguous matches
  leave the result incomplete.
- An interrupted tool can have native status `CANCELED` even when its earlier export still says
  `RUNNING`. Native statuses observed were 2 (`RUNNING`), 3 (`DONE`), 6 (`CANCELED`) and 7
  (`ERROR`), and in long conversations also 5 (`CLEARED`).
- In a long conversation Antigravity can remove the content of old steps from the database. They keep
  their type, metadata and status 5. Slugline restores such a step from an export record with the
  same step, type, source and time that is finished, has content, is not clipped and does not
  contradict what the database still holds. The time must match exactly or both exports must agree.
  Otherwise the conversation is partial, and the diagnostic counts the step as `content cleared by
  Antigravity`. Slugline then returns what is left, such as a prompt or an unfinished export record.
- While a session is being written, a `RUNNING` step with no content yet and native rows beyond the
  summary's `step_count` leave the result complete. Fewer rows than `step_count` do not.

**Metadata.** `conversation_summaries` supplies `conversation_id`, `title`, `preview`, `step_count`,
`workspace_uris`, `parent_conversation_id` and `last_modified_time`. For a missing parent link,
Slugline checks `conversation_parents.parent_id` and then field 6 of the native
`trajectory_metadata_blob` row with `id='main'`. Field 5 identifies the root for exclusion checks.
The latest `conversations_fts` row with `chunk_index=-1` supplies
archive status and fallback title and workspace. Conflicting rows produce `malformed_metadata`.
Annotation `title` and `archived` values take precedence. An annotation can also clear the archived
flag.

Workspace values are absolute local paths or percent-encoded local `file://` URIs. The reader uses
recorded summary workspace metadata and, when needed, the native `trajectory_metadata_blob`
workspace (row `id='main'`, URI fields `1.1` and `7`), a unique exact-ID history or cache mapping,
or an ancestor's recorded cwd. The reader reports malformed local paths. The probed metadata
lacked a dependable git branch or headless-vs-interactive distinction. The limits are 1 MiB per
annotation and 16 MiB per workspace mapping file.

**Entries.** Explicit requests become user messages. Corroborated `<ADDITIONAL_METADATA>` and
`<USER_SETTINGS_CHANGE>` blocks become separate automated user metadata with the tags removed.
Planner responses supply messages, reasoning and one entry for the step's tool calls. The first
call supplies its tool name. Model tool results preserve known names. System text, failures and
interruptions can produce metadata.
Native `CONVERSATION_HISTORY` records had no text in the observed exports. Every emitted entry
receives a dense position and a `step:<index>:<ordinal>` source ID with a suffix for split segments.

When a native `RUN_COMMAND` step includes the command in field `28.2`, compact search covers
the whole entry. For output alone, it covers the last 2 KB. This rule also applies when Slugline
supplements the native step from an export. For conversations read from their logs alone, compact
search covers each full `RUN_COMMAND` entry. `CHECKPOINT` steps become automated `meta/compaction` entries.

Slugline reads ringleader archive exports as standalone records. A `RUN_COMMAND` record with
`source` set to `MODEL` becomes a tool result. Compact search covers its last 2 KB and can miss
the command at the start. A `CHECKPOINT` record from `SYSTEM` becomes automated metadata with
subtype `checkpoint`.

The observed protobuf paths below are relative to `step_payload`. Metadata timestamps use
`5.1.1` for seconds and `5.1.2` for nanoseconds. Tool names use `5.4.2`. Slugline also reads
the separate metadata column.

| Step | Type number | Text or call fields |
| --- | ---: | --- |
| `USER_INPUT` | 14 | `19.2`, otherwise the text items `19.3.1` |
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

**Coverage and recovery.** Missing summaries, damaged logs, unexpected step counts and
unverifiable supplements can give exit 1. A native step with a malformed payload produces
`malformed_records`. The diagnostics count steps and export lines per reason and name unknown step
types, formats and statuses by number. Other valid steps remain readable. A conversation with no decodable steps
can return its metadata and an empty transcript.

If the native database cannot be opened, Slugline reports `source_unavailable` and can recover
text from exports. Without a readable export the result can contain zero entries. For opaque
`.pb` conversations, Slugline reconciles both exports against the summary count. Gaps, duplicate
indices, conflicting versions or clipped-only content give `unsupported_transcript` with
available text. Binary media and internal trajectories fall outside explicit conversation history.

**Change detection.** Fingerprints cover the conversation files, database sidecars, both exports,
annotations and resolved metadata. A changed conversation gets a full read. Slugline checks
dependencies again during parsing. A change to an unrelated summary can leave the conversation
reusable. A conversation that an older reader stored as partial is [read once
more](../architecture.md#partial-sessions-of-an-older-reader).

**Exclusions.** Listing a conversation ref hides it and its descendants. Listing a conversation
file hides that conversation. Listing the summary database, history or
cache removes that metadata source. A legacy transcript needs the summary count for verification.
A live folder covers the conversations inside it. List archive copies separately.

**Timeline.** A recorded parent makes a conversation a child. Its entries are automated and
searchable, and `search --human-only` skips them. Timeline spans cover independent conversations,
including forks with copied history.

**Evidence.** Verified on macOS with Antigravity CLI 1.6.1 on 2026-12-19. Before probes, the explicit
CLI inventory contained 83 conversations (78 modern SQLite, five legacy `.pb`). Comparison of the
native steps against exports found 54 native rows omitted from the full JSONL. Four marker-tagged
probe conversations exercised headless and interactive usage, resume, tool and reasoning output,
workspace URI escaping, fork, compaction, rename, rewind, interruption and archive. Five existing
child conversations established recorded parent links. The synthetic expected entries and coverage
checks live in `tests/readers_antigravity.rs` and `tests/fixtures/antigravity-entries.golden.json`.
No fixture contains a real conversation.

Status 5 and the restoration rules follow the reader of Slugline 0.10.0. The probes above did not
cover them.

The original smoke run discovered all 87 explicit conversations, including the four probes. It
returned complete coverage for 81 modern conversations and partial coverage for one modern
conversation whose supplemental context had only a full, second-resolution export. The native
prompt remained readable. All five older `.pb` conversations reported partial coverage. Exact
reads of the four probes and five child conversations completed successfully, and a warm refresh
reused all 87 conversations.

Other implementations document parts of this layout, including [agentgrep's Antigravity CLI
backend](https://agentgrep.org/backends/antigravity-cli/), [agentsessions' transcript store](https://github.com/baum-ai/agentsessions/blob/main/antigravitytranscript/store.go),
and [ai_session_export's Antigravity reader](https://github.com/grapeot/ai_session_export/blob/main/src/ai_session_export/sources/antigravity.py).
