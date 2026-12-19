# Native session stores

How each agent stores its sessions, what slimetrail reads from them, and how that was established.
These documents describe the agents, not slimetrail's code; [architecture](../architecture.md)
covers how the readers work. Store roots and their environment overrides are in [getting
started](../user/getting-started.md#where-slimetrail-finds-sessions).

| Agent | Store | Reference |
| --- | --- | --- |
| Antigravity CLI | Per-conversation SQLite with protobuf steps, JSONL exports, and shared summary database | [antigravity-cli.md](antigravity-cli.md) |
| Claude Code | Project JSONL transcripts | [claude-code.md](claude-code.md) |
| Codex | Rollout JSONL, plain or zstd-compressed, plus a title index | [codex.md](codex.md) |
| Cursor | JSONL agent transcripts plus per-chat `meta.json` and `store.db` | [cursor.md](cursor.md) |
| Devin | One SQLite `sessions.db` | [devin.md](devin.md) |
| Droid | Session JSONL plus companion settings | [droid.md](droid.md) |
| OpenCode | One SQLite `opencode.db` with the 2.x schema | [opencode.md](opencode.md) |
| Pi | Session JSONL with a header record | [pi.md](pi.md) |
| check-agent-logs | The Python reader slimetrail replaced, and the deliberate differences from it | [check-agent-logs.md](check-agent-logs.md) |

## How the evidence was established

- **Fixtures.** Compatibility is checked against synthetic normalized-entry and query goldens
  generated from loadout's `check-agent-logs` reader (`tests/fixtures/jsonl/generate.py`,
  `tests/fixtures/query/generate.py`), plus independent tests of indexing, roots, failures and
  queries. This covers the fixture formats, not every historical agent release. No real transcript
  is a fixture.
- **Probes.** Expected entries for Antigravity CLI, Devin and OpenCode were hand-written from probe sessions of
  Antigravity CLI 1.6.1, Devin CLI 3000.14 and OpenCode 2.4.2/2.4.3 (`tests/readers_antigravity.rs`,
  `tests/readers_devin.rs`, `tests/readers_opencode.rs`).
- **Platforms.** Local validation is on macOS; the initial implementation also passed Linux and
  macOS [CI](https://github.com/nielsmadan/slimetrail/actions/runs/44023048762). There is no Windows
  support claim.

Recheck a reader's document after a version bump of its agent, and record the date and version you
verified.

## Rules shared by every store

- **Missing stores.** A selected store that is missing or unreadable makes the result incomplete.
  The ringleader archive is optional and may be absent.
- **Archive routing.** The [ringleader](https://github.com/nielsmadan/ringleader) archive mixes
  agents in one folder. A transcript is attributed only by a positive format marker naming its agent
  (listed in each agent's document). A file whose first identifying record names no agent, or is
  ambiguous or malformed, is diagnosed once, as `archive_format_unknown`, by the Claude reader (by
  the Codex reader for a `.jsonl.zst` file) and never attributed.
- **Records being written.** A final JSONL line without a trailing newline that is not valid JSON is
  treated as still being written while the file was modified less than 10 minutes before the command
  started; the source is reread on every refresh until then. After that it counts as malformed.
- **Malformed and unknown records.** Stable malformed records keep the usable entries, with
  diagnostics. Unknown records with searchable content become metadata entries; records without
  searchable content may be ignored.
- **Reasoning.** Native `thinking` and `reasoning` blocks become metadata entries with subtype
  `reasoning`, in source order beside the messages and tools around them.
- **Working directories.** Stored cwd paths are expected to be absolute; a stored `~` is not
  expanded. A cwd is never reconstructed from a lossy project-folder slug.
- **No mutations.** Slimetrail never writes to a store or opens an agent's database through SQLite;
  see [private SQLite snapshots](../architecture.md#private-sqlite-snapshots).

## What counts as a tool result

Under compact coverage only the last 2 KB of a tool result is searched. An entry that mixes a tool
call and its result is searched in full.

| Agent | Tool result |
| --- | --- |
| Antigravity CLI | A separate model tool-result step, with mixed command and output entries searched in full |
| Claude Code | A content entry made only of `tool_result` blocks, or a string `toolUseResult` |
| Codex | `function_call_output` or `custom_tool_call_output` |
| Cursor | An entry made only of tool-result blocks |
| Devin | A `tool_result` node |
| Droid, Pi | A `toolResult` or `tool` message |
| OpenCode | A `tool_result` entry split from a tool part |
