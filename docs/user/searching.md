# Searching

- [Match text](#match-text)
- [Search for several patterns](#search-for-several-patterns)
- [Require or exclude patterns](#require-or-exclude-patterns)
- [Match whole words](#match-whole-words)
- [Narrow the sessions searched](#narrow-the-sessions-searched)
- [Filter matching entries](#filter-matching-entries)
- [Ranking](#ranking)
- [Read the output](#read-the-output)
- [Jump to a match](#jump-to-a-match)
- [Print only refs](#print-only-refs)
- [Count matches](#count-matches)
- [What compact coverage leaves out](#what-compact-coverage-leaves-out)
- [Defaults](#defaults)

## Match text

A query is a **literal substring** by default. There is no fuzzy or semantic search.

```sh
slimetrail search 'connection refused'
slimetrail search -E 'timeout|retr(y|ies)'
slimetrail search -w -- '-foo'
```

Case is **smart** by default, for literal and regex queries and for text and JSON output alike: a
query with no uppercase letter matches case-insensitively, and one containing an uppercase letter
(Unicode `is_uppercase`) matches case-sensitively. For a literal query every character counts. For a
regex only literal characters, character-class literals and range endpoints count, so `\W`, `\S`,
`\p{Lu}`, `[[:upper:]]` and the `i` in `(?i)` leave a pattern case-insensitive, while `[A-Z]`,
`[a[B]]` and `\x41` make it case-sensitive.

| Flag | Effect |
| --- | --- |
| `-S` / `--smart-case` | Smart case (default). |
| `-i` / `--ignore-case` | Always case-insensitive. |
| `-s` / `--case-sensitive` | Always case-sensitive. |
| `-F` / `--fixed-strings` | Literal substring (default). |
| `-E` / `--regex` | Rust regular expression. |

Within each group the last flag wins, so `-i -s Needle` is case-sensitive and `-s -i Needle` is not.
When a script forwards a user's query, pass `-i` or `-s` explicitly rather than relying on smart
case.

Case-insensitive matching uses Unicode simple case folding. It is not accent normalization or full
multi-character folding. Regexes use [Rust regex
syntax](https://docs.rs/regex/latest/regex/#syntax): no look-around or backreferences, and inline
flags such as `(?i)` and `(?-i)` override the case mode for the part of the pattern they cover. A
regex that does not parse is rejected, and so is an empty literal. A single pattern ignores
zero-width matches. See [several patterns](#search-for-several-patterns) for the stricter rule.
Matches are non-overlapping and counted separately in each title and entry.

Put `--` before a query that starts with `-`.

## Search for several patterns

Repeat `-e PATTERN` / `--regexp PATTERN`, or pass `-f FILE` / `--file FILE` for one pattern
per line. `-f -` reads from stdin and can be used once. Pattern files must be UTF-8. An initial
BOM, line-ending carriage returns and empty lines are ignored. Other whitespace is part of the
pattern. Pattern files and stdin allow 64 KiB per line and 16 MiB total, including line endings.
A pattern starting with `-` is accepted after `-e` without `--`.

```sh
slimetrail search -e 'timeout' -e 'retry' --scope all
slimetrail search -E -f errors.regex --agent codex
```

By default a session can match any pattern. Counting takes the earliest match in each entry or
title, then resumes after it, so overlapping matches count once. When matches start at the same
position, the first pattern wins. The positional query comes first, then the `-e` values in order,
then the lines of each `-f` file in order.

`-F` / `-E`, case flags and `-w` apply to every pattern. Unlike ripgrep, slimetrail decides smart
case independently for each pattern. When more than one distinct pattern is given, none may
produce a zero-width match, even a boundary assertion such as `\b`. Up to 256 distinct patterns
are accepted after removing exact duplicates. Large sets of case-insensitive patterns can make
searches slower.

## Require or exclude patterns

`--all-match` requires every positive pattern somewhere in the same session. They need not
be in the same entry. `--not PATTERN` excludes a session if that pattern occurs anywhere in
its searchable text. Repeat `--not` to exclude on any of several patterns. Use at least one
positive pattern. The 256-pattern limit covers positive and negative patterns together, with
duplicates removed within each group.

```sh
slimetrail search -e 'timeout' -e 'retry' --all-match --not 'rollback'
```

Entry filters and compact coverage apply to negatives too. A negative in an entry ruled out by
`--role`, `--kind` or the time bounds does not exclude the session. A negative in a native title
can exclude it when no entry filter is active. If the search is incomplete, unreadable text
might contain a negative that would have excluded a result.

Scores, counts and snippets come from positive matches only. Two overlapping positives can
both satisfy `--all-match` while counting as one match.

## Match whole words

`-w` / `--word-regexp` keeps only matches whose neighbouring characters are not word characters
(Unicode `\w`: letters, marks, digits, connector punctuation and join controls); the start or end of
the text counts as a non-word neighbour. Like ripgrep it uses half word boundaries, so the match
itself may begin or end with a non-word character:

- `-w rust` matches `rust code`, but not `trust`, `rusty` or `rust_`.
- `-w 'Result<T>'` matches `use Result<T> here`.

With `--regex`, each pattern is validated on its own before it is wrapped. A single `-w` regex
that permits zero-width matches counts only its non-empty matches.

## Narrow the sessions searched

| Option | Effect |
| --- | --- |
| `--scope siblings` | Default. Sessions whose working directory is the target directory or shares its parent. |
| `--scope current` | Sessions whose working directory is the target directory. |
| `--scope subtree` | Sessions whose working directory is the target directory or anywhere below it. |
| `--scope all` | Every session, including those with an unknown working directory. |
| `--cwd PATH` | Use PATH as the target directory instead of the current one; `~` is expanded. |
| `--app TEXT` | Sessions whose working directory contains TEXT, ignoring case. Overrides `--scope`. |
| `--days N` | Sessions whose source changed in the last N days. |
| `--kind message,tool,meta` | Only search these entry kinds; default `all`. |
| `--agent NAME[,NAME…]` | Only these agents; see [choose agents](getting-started.md#choose-agents). |
| `--session REF[,REF…]` | Only these sessions (`agent:id`), comma-separated or repeated. |
| `--branch NAME` | Sessions the agent recorded on this git branch. |
| `--archived include\|only\|exclude` | Keep archived sessions (default), keep only them, or leave them out. |

Scope compares normalized paths lexically and by whole path components, so `subtree` from
`/work/app` covers `/work/app/crates` but not `/work/application`. A stored `~` in a session's
directory is not expanded.

`--session` ignores `--scope`, `--cwd` and `--app`; `--agent`, `--days`, `--kind`, `--branch` and
`--archived` still apply. A ref outside `--agent` is a usage error. Without `--agent`, only the
refs' agents are read. A ref that matches no session gives an empty result, not an error.

`--branch` matches the branch the agent recorded, exactly and case-sensitively. Cursor and Devin
record no branch, so their sessions never match it. An empty `--branch` is ignored. `--archived`
covers the ringleader archive, Codex's native archive and sessions marked archived by
Antigravity CLI or OpenCode.

`--days` uses **source freshness**. File-backed sessions use modification times. Devin and OpenCode
use native update times. Antigravity CLI also considers summary updates, conversation files and
step timestamps. A recently changed session can match even when its conversation is older.

An empty result in `siblings` scope without `--app` or `--session` adds a `siblings_scope` note
naming the parent directory that was searched and suggesting `--scope all`. Use `--scope all` when
the conversation may have started somewhere else.

## Filter matching entries

```sh
slimetrail search 'migration' --role user,assistant --kind message
slimetrail search 'migration' --human-only --since 2026-11-01 --until 2026-11-07
```

| Option | Effect |
| --- | --- |
| `--role ROLE[,ROLE…]` | Match exact, case-sensitive roles as shown by `entries`. Comma-separated or repeated values match any of those roles. |
| `--human-only` | Match only non-automated `user` messages. |
| `--since WHEN` | Include entries at or after this ISO date or datetime. |
| `--until WHEN` | Exclude entries at or after this ISO datetime. For a date alone, include that entire local day. |

Each bound can be used alone; neither supplies a default for the other. Comparisons use stored
millisecond timestamps. An entry without a usable timestamp cannot match an active date bound.
Dates and datetimes without an offset use `--time-zone`, then `TZ`, then the system zone. A date
starts at local midnight; a date-only `--until` ends at the next local midnight. Use an explicit UTC
offset if a local datetime is ambiguous or skipped by a daylight-saving change. Invalid or
non-increasing bounds are usage errors before the index is opened.

These filters intersect with one another and with `--kind` before counts, scores, first-match times,
and snippets are calculated. Any of them excludes native titles from matching, though titles still
appear as session metadata. `--days` can be combined with them and still tests source freshness.

## Ranking

Results are grouped by session. A session's score sums its non-overlapping occurrences, weighted
**native title 5, message 3, metadata 2, tool 1**. Only native titles count as titles. Slimetrail
displays derived titles and scores their text where it occurs in entries. `--kind` alone keeps
native-title matches.

A term in a Claude system reminder or Codex environment record scores as metadata. A term in the
question scores as a message. `--human-only` matches just the question in this example.

| `--sort` | Order |
| --- | --- |
| `recent` | Last activity, newest first. |
| `least-recent` | Last activity, oldest first. |
| `oldest` | First activity, oldest first. |
| `first-match` | Time of the session's earliest matching entry, earliest first. |
| `score` | Score, highest first; ties by last activity, newest first. |

`first-match` uses only entries with a timestamp; a title match or an untimed entry does not set the
time. In every time order, sessions without the time come last. Ties in a time order go by score,
and remaining ties by agent and session id. Snippets follow the order of the session, with the title
first, not the strength of the match.

## Read the output

Text output prints one block per returned session as soon as its place is final: its `ref`, title
(when there is one), working directory and last update, the occurrence count and score, and labelled
snippets. Under `--sort oldest` a block also shows when the session started, and under `--sort
first-match` the time of its first match. `recent`, `least-recent` and `oldest` print each session
as soon as its place is final and stop once `--max-results` blocks are out. `score` and
`first-match` rank everything and print at the end. A closing `Returned sessions: N` line counts the
sessions printed.

An empty search prints `No matches.` A search that could not read every selected source says `search
incomplete`, including when it found nothing in the sources it could read.

With `--color auto` (the default), matched text in each snippet is bold and underlined on a
terminal. Redirected output, `TERM=dumb` and a nonempty `NO_COLOR` print plain text.
`--color always` forces highlighting even in those cases, for example when piping to `less -R`.
`--color never` turns it off. This flag does not affect JSON, ref-only output or the preview.
Terminal control characters and bidirectional formatting characters are shown as escapes in text
output. Ordinary Unicode is printed as is. `--format json` returns the original values.

While a search scans sessions the index does not have yet, an interactive terminal shows the first
matching session and snippet as a preview. `--no-preview-snippet` shows only the ref in that
preview. The final results keep their snippets. Count mode does not show a preview.
A broad query over a large unindexed history, or one with many sessions sharing a timestamp, can
take longer to finish.

Closing stdout early, as `| head -n 1` does, stops the search with exit 0; diagnostics still go to
stderr.

## Jump to a match

```sh
slimetrail search 'flaky test' --scope all --with-locations
slimetrail read codex:SESSION_ID --around-entry 42
```

Take the session ref and the number from a snippet labelled `[entry 42]`. `--with-locations` adds
this label to entry snippets, including the interactive preview when it shows a snippet. Title
snippets have no entry number. JSON adds a [parallel array](json.md#command-data) instead of
changing the snippet strings. Refs-only output is unchanged.

The number is a zero-based position among the session's normalized entries, the same `index`
printed by `entries`. A rewrite or reader upgrade can move it or make it refer to a different
entry. Re-run the search if the target is stale. See [read an entry window](sessions.md#read-an-entry-window).

## Print only refs

`-l` / `--refs-only` prints only the `ref` (`agent:id`) of each returned session, one per line, in
result order and capped by `--max-results`. Nothing else goes to stdout: no footer, and nothing at
all when there are no matches. Refs are escaped like other text output. Diagnostics still go to
stderr and the exit code is unchanged. `--max-snippets` and `--context` have no effect, and
combining `-l` with `--format json` is a usage error, since JSON results already include `ref`.

```sh
slimetrail search -l 'flaky test' --scope all | head -n 1 | xargs -I{} slimetrail read {} --mode log
```

## Count matches

`-c` / `--count` prints only the number of matching sessions and the number of occurrences.
It checks every candidate session, so it can be slower than newest-first search, which stops
after `--max-results` hits. It uses the same filters, pattern matching and coverage as ordinary
search. Incomplete searches report totals from available data and still exit with code 1.

```sh
slimetrail search 'timeout' --count --scope all
```

`--sort`, `--max-results`, `--max-snippets`, `--context` and `--with-locations` do not affect
totals. `--count` cannot be combined with `-l` / `--refs-only`. With `--format json`, totals
appear in [`data.total`](json.md#command-data) instead of per-session hits.

## What compact coverage leaves out

With the default `compact` [coverage](index.md#choose-search-coverage), a search skips reasoning and
the start of long tool results: only the last 2 KB of each tool result is searched. `--kind tool`
therefore matches tool calls in full and tool results only in their last 2 KB. Regex anchors such as
`^` apply to the searched part, so in compact `^` matches at the start of a tool result's last 2 KB.
Snippets come from the same part. Everything remains readable with `read`.

When the config does not set `coverage`, a compact search adds a `search_coverage` note saying what
was not searched. When `--kind` names `meta` or `tool` explicitly, it adds `coverage_excluded`
instead. Neither changes the exit code.

## Defaults

| Option | Default |
| --- | --- |
| `--max-results` | 50 |
| `--max-snippets` | 3 |
| `--context` | 160 characters around each match |
| `--sort` | `recent` for text, `score` for JSON |
| `--kind` | `all` |
| `--scope` | `siblings` |
| `--archived` | `include` |
