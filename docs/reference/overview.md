# Native session stores

[Slugline](https://github.com/nielsmadan/slugline) reads the native stores. The behavior described
here follows the version in [Cargo.lock](../../Cargo.lock). See [getting started](../user/getting-started.md#where-slimetrail-finds-sessions)
for store roots and [architecture](../architecture.md) for indexing and search.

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

- **Fixtures.** The [CLI goldens](../../tests/fixtures/cli-goldens/README.md) cover all eight
  agents. The [check-agent-logs reference](check-agent-logs.md) supplies earlier synthetic JSONL
  and query fixtures. Each fixture covers a specific record shape.
- **Probes.** Expected entries for Antigravity CLI, Devin and OpenCode were hand-written from probe sessions of
  Antigravity CLI 1.6.1, Devin CLI 3000.14 and OpenCode 2.4.2/2.4.3 (`tests/readers_antigravity.rs`,
  `tests/readers_devin.rs`, `tests/readers_opencode.rs`).
- **Platforms.** The initial implementation passed Linux and macOS
  [CI](https://github.com/nielsmadan/slimetrail/actions/runs/44023048762).

Check reader behavior when the Slugline version changes. Update the agent version and evidence
date only after a new probe.

## Rules shared by every store

- **Missing stores.** A default store root or database that does not exist counts as empty and
  complete. Any other read error, and any folder named in `[stores]` that does not exist or cannot
  be read, makes the result incomplete. The default ringleader archive is optional and may be
  absent.
- **Archive routing.** The [ringleader](https://github.com/nielsmadan/ringleader) archive mixes
  agents. Slugline identifies transcripts by record markers. With Claude selected, an ambiguous
  plain JSONL transcript produces `archive_format_unknown`. Codex reports this for compressed
  rollouts. Duplicate refs prefer a live source, then the newest file, then path order.
- **Records being written.** A valid final line without a newline can still yield entries. For
  plain JSONL, an invalid final line without a newline triggers a recheck while the file was
  modified less than 10 minutes before the command started. After that it counts as malformed.
- **Malformed and unknown records.** Stable malformed records keep the usable entries, with
  diagnostics. Unknown records with searchable content can become automated metadata.
- **Titles.** A native title takes precedence. A derived title uses the first eligible user
  message, with whitespace collapsed and a limit of 120 characters. System context, peer messages,
  tool results and command output are skipped. Only native titles get their own search document.
- **Reasoning.** Native `thinking` and `reasoning` blocks become metadata entries with subtype
  `reasoning`, in source order beside the messages and tools around them.
- **Working directories.** Stored cwd paths are expected to be absolute; a stored `~` is not
  expanded. A cwd is never reconstructed from a lossy project-folder slug.
- **Read-only stores.** Slugline uses [private SQLite snapshots](../architecture.md#private-sqlite-snapshots)
  to read agent databases.

## What counts as a tool result

Under compact coverage, Slimetrail searches only the last 2 KB of each tool result. It searches
the whole entry when the reader identifies a combined tool call and result.

| Agent | Tool result |
| --- | --- |
| Antigravity CLI | A separate tool result in a native or reconciled step, or a model result in a ringleader export |
| Claude Code | A content entry made only of `tool_result` blocks, or a string `toolUseResult` |
| Codex | `function_call_output` or `custom_tool_call_output` |
| Cursor | An entry made only of tool-result blocks |
| Devin | A `tool_result` node |
| Droid, Pi | A `toolResult` or `tool` message |
| OpenCode | A `tool_result` entry split from a tool part |

For Antigravity CLI, compact search covers the whole `RUN_COMMAND` entry when the native step
includes the command. Native output alone counts as a tool result, even when supplemented from
an export. When the reader uses conversation logs alone, compact search covers the whole entry.
A `CHECKPOINT` step has subtype `compaction`. In a ringleader export, a
`RUN_COMMAND` record from `MODEL` counts as a tool result, so compact search can miss the command
at the start. A `CHECKPOINT` record from `SYSTEM` has subtype `checkpoint`.
