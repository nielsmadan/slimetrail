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

`read` and `entries` check the selected agent's full inventory. They reuse a current indexed
session or read new and changed sessions from the store, even during an index update. Scope,
`--app`, `--days`, `--kind`, `--branch` and `--archived` do not filter an explicit ref. When given,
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

One record can yield several entries. A Claude system reminder followed by a question yields
automated metadata and a user message. `read --mode lite` shows the question. `--mode full` also
shows the reminder. A wrapped slash command appears as command text, with its local output as
separate metadata.

## Read the last entries

```sh
slimetrail tail codex:SESSION_ID
slimetrail tail claude:SESSION_ID -n 20 --kind message,tool --format json
```

`tail` returns the last `-n` entries of one session (default 10), oldest first, in the same shape as
`entries`. Each entry keeps its `index` from the whole session, so it can be passed to `read
--around-entry`. `--kind` keeps only entries of those kinds before counting; text output prints
each entry's text.

`tail` reads the requested session from its store on every call. It opens an existing index only
to [clear excluded sessions](excluding.md). Without an exclusion list it ignores `--index-dir`.
Only `--kind` filters the entries. The agent in the requested ref must be among those selected by
`--agent`. If you omit `--agent`, the refs in `--session` select their agents. For example,
`tail codex:s --session claude:t` exits 2 because `--session` selects only Claude.

For Antigravity, Cursor, Devin and OpenCode, it stages private database copies under
`slimetrail-tail-UID` in `TMPDIR` or the system temporary directory. Each call removes its own
copies. The next call clears copies left by an interrupted read.

For Claude, Codex, Droid and Pi, `tail` checks filenames containing the ID, including archived
copies. A live match wins among those files. If none matches, it checks the remaining headers,
which can take seconds on a large store. A renamed copy can therefore go unnoticed. Cursor looks
up the exact file stem. Devin and OpenCode look up the session in their database. Antigravity
checks the requested conversation and parent metadata, then reads the native steps and available
exports.

Completeness covers the lookup and the session read. A damaged transcript elsewhere can fall
outside this scope. A missing ref in a complete inventory gives exit 2. Incomplete results give
exit 1. For example, if the live Codex directory is unreadable, `tail` can return a matching archived
session and its entries with a diagnostic. A partial conversation can return session metadata
with some or zero entries.

A transcript can grow during parsing and still pass the stability check. If parsing fails,
`tail` repeats the lookup and tries once more. When an incomplete lookup finds no usable source
or both parse attempts fail, `tail` exits 1 with `session: null` and an empty `entries` array.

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

A stored title takes precedence. Otherwise Slugline can derive one from the first eligible user
message. A Claude reminder, Codex environment context or Droid hook output can precede the
question that supplies the title. See [native session stores](../reference/overview.md) for
agent-specific metadata.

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
- **Spans.** A gap between events of at most `--idle-minutes` (default 30) stays in the same span.
  A longer gap starts a new one. A span ends at its last event, with no idle time added, so a single
  event lasts zero minutes. The prompt count includes each non-automated user message, the same test
  as `search --human-only`. A reminder and a question in one record count as one prompt.
- **Daily totals.** Overlapping spans from different sessions are merged before they are split at
  midnight in the selected zone, so the sum of the sessions' totals can exceed a day's total.

A session is included only if its source changed at or after `since`, so an old file left unmodified
is excluded even if its records overlap the window. An explicit window in the past is not limited
relative to today. Entries without a usable timestamp are skipped, with one counted note per source,
and make the timeline incomplete. `--kind` does not remove timeline events.

Antigravity child sessions (with a parent in the summary or the conversation's own database),
subagent sessions of Claude Code and Cursor
(with a parent session or under a `subagents` path), Devin subagent sessions and OpenCode child
sessions are left out of the timeline, even when named
with `--session`; search still includes them. Other agents' child sessions are included. The
timeline takes the same session filters as search.
