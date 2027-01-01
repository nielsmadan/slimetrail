# JSON output

- [Envelope](#envelope)
- [Exit codes](#exit-codes)
- [Partial results](#partial-results)
- [Informational diagnostics](#informational-diagnostics)
- [Session fields](#session-fields)
- [Command data](#command-data)
- [Entry](#entry)
- [Streamed entries](#streamed-entries)
- [Call slimetrail from a script](#call-slimetrail-from-a-script)

Pass `--format json` to any command for one JSON document on stdout, followed by a newline. This is
protocol **version 1**, the external contract of slimetrail. It is versioned independently of the
crate and of the index schema, and internal Rust types are not the wire format. Object key order is
not part of the contract.

Text output is for people: it escapes control characters and may change. Scripts should request
JSON.

## Envelope

```json
{"version":1,"incomplete":false,"diagnostics":[],"data":{"count":0,"sessions":[]}}
```

| Field | Meaning |
| --- | --- |
| `version` | Protocol version, currently `1` |
| `incomplete` | Some selected source could not be covered, or a fatal error occurred |
| `diagnostics` | Array of `{agent: string\|null, source: string\|null, code: string, message: string}` |
| `data` | Command-specific value; `null` after a fatal error before any data, or for an exact read that could not be established |

Diagnostics are also printed to stderr as `code: [agent source] message`, leaving out fields that
are not known. Codes and messages are operational details. Completeness is signalled by `incomplete`
and the exit code, never by an empty `diagnostics` array.

## Exit codes

| Exit | Meaning |
| --- | --- |
| **0** | Complete, including an empty result |
| **1** | Partial source coverage, even if every selected store failed |
| **2** | Invalid arguments, or a fatal runtime or index failure |

A runtime fatal error still prints an envelope, with `incomplete: true`, `data: null` and a `fatal`
diagnostic. Argument parsing errors can instead print clap's usage text to stderr with no JSON. A
closed stdout pipe exits 0 quietly; it does not mean a downstream consumer received a whole
document.

## Partial results

A result with `incomplete: true` can still carry useful data. Never treat it as complete, and never
treat missing data from a partial result as proof that something does not exist.

| Code | When | Effect |
| --- | --- | --- |
| `index_required` | `sessions` or `timeline` left an agent out because its pending work did not fit the time limit. The message gives pending sessions, log bytes, estimated time and index size, and says to run `slimetrail index`. | One per agent, with `source: null`. An agent indexed before answers from that build; one never indexed contributes nothing. |
| `refresh_in_progress` | `sessions` or `timeline` could not start its refresh within 5 s because another process was refreshing the same index, unless your list waits only for a [deleted session to be cleared](excluding.md#when-a-session-disappears-from-its-store). | Answers from the last completed index; sessions the other process is indexing may be missing or stale. `agent` and `source` are null. |
| `coverage_rebuild_pending` | A coverage change was interrupted. `sessions` and `timeline` report it with exit 1 until `slimetrail index` completes the rebuild; retrying does not clear it. | Search scans the stores instead and reports it as informational. |
| `unsupported_legacy_store` | The selected OpenCode store uses the 1.x format. | Start OpenCode 2 to migrate the store. |
| `migration_pending` | The OpenCode move to the 2.x schema is unfinished. | OpenCode 2.x rows remain available; start OpenCode 2 to complete migration. |
| `unsupported_transcript` | Available records cannot establish complete transcript coverage, including opaque Antigravity CLI histories, unverifiable export supplements and steps whose content Antigravity has cleared. | Returns available text with exit 1. |
| `source_unavailable`, `metadata_unavailable` | A store, file or metadata source could not be read consistently. | Names the agent and source when known. A damaged Antigravity database can yield entries from exports or an empty conversation. |
| `incomplete_inventory` | The sessions of a store could not all be listed, or indexed sessions whose files cannot be seen were left out while a deleted session is [being cleared](excluding.md#when-a-session-disappears-from-its-store). | Other known sessions are kept. |
| `duplicate_identity` | Two live sources in the same agent share one session ID, for example across configured `[stores]` folders. | Keeps results incomplete (exit 1) rather than crashing or silently dropping a session. |
| `malformed_records`, `malformed_metadata` | The reader found invalid records or metadata. | Returns usable data. A malformed native Antigravity step can leave a conversation with zero entries. |

An unreadable or malformed Codex title index produces one shared diagnostic. A cached partial
session keeps its diagnostics and exit 1 until the source changes, a required recheck succeeds or an
updated Antigravity reader reads it again.

When nothing selected has data to answer from, `data` is the command's empty shape: `{"count": 0,
"sessions": []}` for `sessions`, `{"sessions": [], "daily_active_minutes": {}}` for `timeline`.

JSON output never prompts. `slimetrail index` is never limited; it waits up to an hour for another
refresh, and that wait timing out is a fatal exit 2. Opening an index also fails with exit 2 if it
cannot take the shared lifecycle lock within 60 s, or cannot get the index to itself within 60 s to
[clear excluded sessions](excluding.md#remove-text-that-is-already-indexed); `forget` waits up to
60 s as well. A query that has spent 240 s on that clearing fails with exit 2 too and names the
command that finishes it. `forget --check` waits up to 5 s before reporting `index_busy` with exit 0.

For an exact `read`, `entries` or `tail` ref that does not exist, a complete inventory produces a
fatal not-found error. If the inventory is partial, `read` returns `data: null`, and `entries` and
`tail` return empty entries with `session: null`, all incomplete. A known session with zero readable
entries can still carry a session object. See [read the last entries](sessions.md#read-the-last-entries).

`read` and `entries` can return an earlier indexed session during incomplete discovery. A
replacement at the same path displaces its old entries. On an incomplete window read, a missing,
hidden or unrenderable target returns `data: null` with exit 1. A renderable target can return a
partial page with invalid optional timestamps set to null and unrenderable neighbors omitted.

## Informational diagnostics

These never set `incomplete` or the exit code by themselves, though they can appear alongside an
incomplete result. All have `agent: null` and `source: null`.

| Code | Meaning |
| --- | --- |
| `search_coverage` | A search on a compact index without a `coverage` setting. Names what was not searched: reasoning, and tool results before their last 2 KB. |
| `coverage_excluded` | A search on a compact index whose explicit `--kind` includes `meta` or `tool`. Says which requested kind is limited. Replaces `search_coverage`. |
| `coverage_mismatch` | The configured coverage (compact when unset) differs from the index's. Asks you to run `slimetrail index`; queries never rebuild for it. |
| `siblings_scope` | An empty `search`, `sessions` or `timeline` result in `siblings` scope without `--app` or `--session`. Names the parent directory and suggests `--scope all`. `sessions` and `timeline` omit it when their index may be missing sessions. |
| `sessions_excluded` | Sessions or files on the [exclusion list](excluding.md) were left out, or entries of the list matched nothing in the stores this run looked at. The message says which, and names up to 20 such entries of each kind. |
| `index_clearing` | Only with an exclusion list. Text of sessions that disappeared from their store is still being cleared from the index files in the background. The answer holds none of it. `slimetrail forget --check` with the same list says `"clear"` once it is gone. See [when a session disappears](excluding.md#when-a-session-disappears-from-its-store). |
| `coverage_rebuild_pending` | On search only: the stores were scanned directly because a coverage rebuild is unfinished. |

Coverage defaults to `compact`. slimetrail 0.1.0 searched all entry text, so the same search can now
return fewer matches under protocol version 1; `search_coverage` signals it. See [choose search
coverage](index.md#choose-search-coverage).

## Session fields

Session objects have these fields. Search hits, read pages and timeline sessions include them
directly rather than in a nested `session` member.

| Field | Type / meaning |
| --- | --- |
| `agent` | `antigravity`, `claude`, `codex`, `cursor`, `devin`, `droid`, `opencode` or `pi` |
| `id`, `ref` | Strings; `ref` is the exact `agent:id` |
| `source` | Source path or provenance; database sources may include a session locator |
| `title`, `cwd`, `branch` | String or null |
| `first_ts`, `last_ts` | RFC 3339 UTC conversation timestamps, or null |
| `parent_ref` | Exact parent `agent:id`, or null when the parent is not known |
| `archived` | Boolean |

Consumers should accept new `agent` values in version 1. See [choose
agents](getting-started.md#choose-agents) to narrow queries to specific agents.

Source freshness, which drives `--days`, is not a session field and differs from `last_ts`.

## Command data

| Command | `data` |
| --- | --- |
| `sessions` | `{count, sessions: [Session]}`; `count` is the number returned |
| `search` | `{query, agents: [Agent], sort: "score"\|"recent"\|"least-recent"\|"oldest"\|"first-match", count, results: [SearchHit]}` |
| `read` | Session fields plus `{mode, body, offset, next_offset, total_chars, returned_chars, truncated}` |
| `entries` | `{entries: [Entry], session: Session\|null}` |
| `tail` | `{entries: [Entry], session: Session\|null}`; the last entries, oldest first, written once the read finishes |
| `timeline` | `{sessions: [TimelineSession], daily_active_minutes: {"YYYY-MM-DD": number}}` |
| `index` | `{discovered, reused, reparsed, removed, failed, elapsed_ms}`; `elapsed_ms` includes any coverage rebuild |
| `forget` | `{removed, indexes_removed, unmatched, unrecognized_files}`; see [the fields](excluding.md#remove-text-that-is-already-indexed) |
| `forget --check` | `{status: "clear"\|"holds"\|"not_checked", sessions: number\|null, reason?: "not_cleared"\|"other_index_versions"\|"index_busy"\|"index_unavailable"}`; counts only, `sessions` is `null` and `reason` is present only when `status` is `"not_checked"`; see [check whether the index holds listed sessions](excluding.md#check-whether-the-index-holds-listed-sessions) |

**Search.** JSON search is written once the search finishes. `sort` echoes `--sort` and is `score`
when none is passed. A `SearchHit` adds `score`, `matches`, `by_kind` (occurrence counts per kind,
including `title`), `snippets` (strings labelled `[title]` or `[role/kind]`) and `first_match_ts`,
the RFC 3339 UTC time of the earliest matching entry that has a timestamp, or null; title matches
have none. It is set whatever the sort. `count` is the number of hits returned after
`--max-results`, not an uncapped total. Scores sum the [occurrence weights](searching.md#ranking).
The payload echoes `query` but not the case mode, so pass `-i` or `-s` explicitly when forwarding a
user's query. Snippets can contain sensitive text.

When searching for more than one distinct positive pattern, `query` is the first pattern and
`patterns` lists all positive patterns in search order. `patterns` is omitted for a single pattern.
With `--not`, `not` lists the distinct negative patterns. With `--all-match`, `all_match` is
`true`. Each field is omitted when its flag is not used.

With `-c` / `--count`, `total` is `{sessions, matches, by_kind}`. `sessions` and `matches` count
all matching sessions and occurrences, and `by_kind` counts those occurrences by document kind.
`results` is empty and `count` is 0. `sort` is still echoed but does not affect the totals.
Without `--count`, `total` is omitted.

With `--with-locations`, each hit also has a `snippet_locations` array parallel to `snippets`. Each
value is the corresponding zero-based entry `index`, or null for a native-title snippet. Occurrences
in the same entry repeat its index. The array is empty when there are no snippets and omitted without
the flag. The snippet strings and protocol version do not change. Pass a non-null location and the
hit's `ref` to `read --around-entry`; do not store the location as a stable ID.

**Read.** `mode` is `lite`, `full` or `log`. `body` is the rendered page and `offset` echoes the
requested start. `next_offset` is an integer only when `truncated` is true. Counts and offsets are
Unicode scalar values (Python string indexing for ordinary text), not bytes or grapheme clusters.
Concatenate pages by following `next_offset` with the same mode. With `--around-entry`, the shape is
unchanged: `body` has `[entry N]` headings, and offsets and counts refer to that rendered window.
Keep the same anchor, context and mode on continuation. A missing target or a mode hiding it gives
exit 2 on a complete source, and exit 1 with the source diagnostics on a partial one. Each call
resolves the ref again, so a rewrite can shift both entry positions and offsets. An offset past the
end returns an empty, untruncated page with the full `total_chars`.

**Timeline.** A `TimelineSession` adds `spans`, `active_minutes`, `start` and `end`. Each span is
`{start, end, minutes, prompts}` with RFC 3339 instants and floating-point minutes, unrounded. A
session's start and end describe its spans. `daily_active_minutes` uses the selected time zone and
merges overlapping spans across sessions rather than summing them.

## Entry

| Field | Meaning |
| --- | --- |
| `index` | Zero-based position among the session's normalized entries |
| `source_id` | Source-specific identifier stable across unchanged rereads and ordinary appends with the same reader |
| `timestamp` | Original timestamp string when present, otherwise an RFC 3339 fallback, or null |
| `timestamp_ms` | UTC epoch milliseconds, or null; can be null while `timestamp` is set |
| `role` | String |
| `kind` | `message`, `tool` or `meta` |
| `subtype`, `tool_name` | String or null; reasoning and compaction are `meta` entries with a subtype |
| `automated` | Boolean marking automated content such as subagent prompts, injected context and hooks |
| `text` | Full normalized entry text |

The Rust API exposes each entry's `origin` alongside `automated`. JSON v1 carries the fields in
this table. A reader upgrade can change entry boundaries, titles, locations, search scores and
timeline prompt counts. See [reading and listing sessions](sessions.md#stream-entries).

## Streamed entries

`entries` writes `data.entries` first, then the session metadata, then `incomplete` and
`diagnostics`. Read through the end of the envelope and check the exit code before accepting the
entries as complete. An error after entries were written ends the document with `session: null`,
`incomplete: true`, a fatal diagnostic and exit 2; it cannot take back what was already written. A
fatal error before any entry uses the normal `data: null` envelope. A killed process or failed write
can still leave truncated JSON. For large sessions, use a streaming JSON parser and wait for the
final fields.

## Call slimetrail from a script

Pass arguments as an array, never through shell interpolation of a query. In Python, use
`subprocess.run([...], capture_output=True, text=True)` without `check=True`, inspect the exit code,
and parse stdout only when a complete document is present. An exit 1 can carry useful results; do
not turn it into a complete empty result in a wrapper. Pin the protocol version you expect
independently of slimetrail's index version.

Source paths, titles, identifiers and entry text are private user data. Do not log whole envelopes
by default.
