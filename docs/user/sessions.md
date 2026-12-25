# Reading and listing sessions

- [Read a transcript](#read-a-transcript)
- [Read an entry window](#read-an-entry-window)
- [Stream entries](#stream-entries)
- [Read the last entries](#read-the-last-entries)
- [List sessions](#list-sessions)
- [Summarize activity](#summarize-activity)

Every session has a `ref` of the form `agent:id`, such as `codex:019a…`. Search results and
`sessions` print it; `read`, `entries` and `tail` take it. Devin subagent sessions use
`devin:ID/AGENT`.

## Read a transcript

```sh
slimetrail read codex:SESSION_ID
slimetrail read codex:SESSION_ID --mode log --max-chars 4000
slimetrail read codex:SESSION_ID --mode log --offset 4000 --max-chars 4000
```

| Mode | Shows |
| --- | --- |
| `lite` (default without a window) | Messages |
| `full` | Messages, metadata and reasoning |
| `log` | Everything, including tool calls and output |

Each entry is printed with its original timestamp when there is one and a `[role/kind]` heading,
with trailing whitespace trimmed and a blank line between entries.

A page holds at most `--max-chars` characters (default 200000) starting at `--offset` (default 0).
Offsets count Unicode characters (scalar values), not bytes. Text output puts only the requested
slice on stdout; when more remains, stderr says `Transcript truncated; continue with --offset N`.
The last page prints no such notice. Keep the same mode when you continue. JSON output carries
`truncated` and `next_offset` instead.

Each call reads the session as it is at that moment. A rewritten transcript can shift offsets
between calls; there is no continuation token pinned to a revision. An offset past the end returns
an empty page.

`read` and `entries` resolve the ref against the agent's store directly, so a session is readable as
soon as it exists, even before it is indexed and while another process is updating the index. Scope,
`--app`, `--days`, `--kind`, `--branch` and `--archived` do not filter an explicit ref, but
`--agent` must include its agent.

## Read an entry window

```sh
slimetrail read codex:SESSION_ID --around-entry 42
slimetrail read codex:SESSION_ID --around-entry 42 --entry-context 0
```

Use the number shown by [search with locations](searching.md#jump-to-a-match) or the `index` from
`entries`. The window contains that zero-based entry and up to two entries on either side.
`--entry-context N` sets the number of neighbors per side; zero shows just the target. Each heading
includes its `[entry N]` label.

Windows default to `--mode log` so tool matches are visible. An explicit mode still applies: hidden
neighbors are omitted without widening the window. If that mode hides the target, use `--mode log`.
If a complete transcript no longer has the requested position, the command exits 2 and suggests
searching again. A partial source still exits 1 with diagnostics and can return a window when its
target is available and visible.

Character pagination is relative to the window. Keep `--around-entry`, `--entry-context` and
`--mode` the same when passing the next offset. Window text escapes terminal controls while
preserving line breaks; offsets and limits count the Unicode scalars before those escapes. JSON
keeps the original window text. A transcript rewrite can shift entry positions and page offsets.

## Stream entries

```sh
slimetrail entries codex:SESSION_ID --format json
```

`entries` returns every normalized entry of one session with its kind, role, timestamps and full
text. It writes the entries first and the session metadata and completeness fields last, so a
consumer must read to the end of the document and check the exit code. See [JSON
output](json.md#entry).

## Read the last entries

```sh
slimetrail tail codex:SESSION_ID
slimetrail tail claude:SESSION_ID -n 20 --kind message,tool --format json
```

`tail` returns the last `-n` entries of one session (default 10), oldest first, in the same shape as
`entries`. Each entry keeps its `index` from the whole session, so it can be passed to `read
--around-entry`. `--kind` keeps only entries of those kinds before counting; text output prints
each entry's text.

`tail` never creates the index, and opens an existing one only to [clear excluded
sessions](excluding.md) from it, so it suits an app that bundles slimetrail just to show
recent context: it reads the session from the agent's store on every call. Without an exclusion list it ignores `--index-dir`,
and it always ignores every filter flag except `--kind`, and `--agent`, when given, must include the session's agent.
For Claude, Codex, Droid and Pi it writes nothing. For Antigravity, Cursor, Devin and OpenCode it
writes private copies of the databases it reads, in a per-user `slimetrail-tail-UID` directory under `TMPDIR` (or
the system temporary directory). Each call removes its own copies, and the next call removes any
left by a killed one. To find the session, `tail` checks only transcripts whose file name contains
the session id, including archived copies; a live transcript still wins over an archived one. For
Claude, Codex, Droid and Pi, when none of them is the session, `tail` reads the header of every
transcript in the store, which can take seconds on a large Codex store; Cursor names every
transcript after its session, so it never needs that. Devin and OpenCode look up the session in
their database. Antigravity looks up the requested conversation and its parent metadata, then reads
the corresponding native database and transcript exports. A copy of a session saved under a file
name without its id is not considered when a transcript named after the id exists.

Because only those transcripts are read, a damaged transcript elsewhere in the store does not make
the result incomplete. An unreadable store or a source that keeps changing while it is read returns
`session: null` with exit 1; an id the complete store does not contain exits 2.

## List sessions

```sh
slimetrail sessions --scope all
slimetrail sessions --app slimetrail --days 14 --format json
```

`sessions` lists session metadata — ref, title, working directory, branch, first and last
timestamps, parent session and whether the session is archived — with the same `--agent`, scope,
`--app`, `--days`, `--session`, `--branch` and `--archived` filters as
[search](searching.md#narrow-the-sessions-searched). It refreshes the index first; see [refreshes
before answering](index.md#refreshes-before-answering).

## Summarize activity

```sh
slimetrail timeline --days 7
slimetrail timeline --since 2026-11-01 --until 2026-11-15 --scope all --time-zone Europe/Berlin
```

`timeline` groups each session's activity into spans and totals active minutes per day. It needs
`--since` or a positive `--days`, not both.

- **Window.** Entries count when their timestamp is in `[since, until)`. `--until` defaults to now.
  A bare `--until` date includes that whole local day. `--days N` is exactly N × 24 hours ending at
  `--until`, even across a daylight-saving change.
- **Time zone.** Values with an explicit offset are absolute instants. Dates and datetimes without
  one use `--time-zone`, then `TZ`, then the system zone. A local time that is ambiguous or skipped
  by a daylight-saving change is rejected; give an explicit offset.
- **Spans.** A gap between events of at most `--idle-minutes` (default 30) stays in the same span; a
  longer gap starts a new one. A span ends at its last event, with no idle time added, so a single
  event lasts zero minutes. A span's prompt count includes only messages a person typed, not
  automated ones.
- **Daily totals.** Overlapping spans from different sessions are merged before they are split at
  midnight in the selected zone, so the sum of the sessions' totals can exceed a day's total.

A session is included only if its source changed at or after `since`, so an old file left unmodified
is excluded even if its records overlap the window. An explicit window in the past is not limited
relative to today. Entries without a usable timestamp are skipped, with one counted note per source,
and make the timeline incomplete. `--kind` does not remove timeline events.

Antigravity child sessions (with a recorded parent), subagent sessions of Claude Code and Cursor
(with a parent session or under a `subagents` path), Devin subagent sessions and OpenCode child
sessions are left out of the timeline, even when named
with `--session`; search still includes them. Other agents' child sessions are included. The
timeline takes the same session filters as search.
