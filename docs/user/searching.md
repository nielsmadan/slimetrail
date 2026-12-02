# Searching

- [Match text](#match-text)
- [Match whole words](#match-whole-words)
- [Narrow the sessions searched](#narrow-the-sessions-searched)
- [Ranking](#ranking)
- [Read the output](#read-the-output)
- [Print only refs](#print-only-refs)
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
regex that does not parse is rejected, and so is an empty literal. Zero-width matches are ignored.
Matches are non-overlapping and counted separately in each title and entry.

Put `--` before a query that starts with `-`.

## Match whole words

`-w` / `--word-regexp` keeps only matches whose neighbouring characters are not word characters
(Unicode `\w`: letters, marks, digits, connector punctuation and join controls); the start or end of
the text counts as a non-word neighbour. Like ripgrep it uses half word boundaries, so the match
itself may begin or end with a non-word character:

- `-w rust` matches `rust code`, but not `trust`, `rusty` or `rust_`.
- `-w 'Result<T>'` matches `use Result<T> here`.

With `--regex` the pattern is validated on its own before it is wrapped. A `-w` regex that can match
the empty string counts only its non-empty matches.

## Narrow the sessions searched

| Option | Effect |
| --- | --- |
| `--scope siblings` | Default. Sessions whose working directory is the target directory or shares its parent. |
| `--scope current` | Sessions whose working directory is the target directory. |
| `--scope all` | Every session, including those with an unknown working directory. |
| `--cwd PATH` | Use PATH as the target directory instead of the current one; `~` is expanded. |
| `--app TEXT` | Sessions whose working directory contains TEXT, ignoring case. Overrides `--scope`. |
| `--days N` | Sessions whose source changed in the last N days. |
| `--kind message,tool,meta` | Only search these entry kinds; default `all`. |
| `--agent NAME[,NAME…]` | Only these agents; see [choose agents](getting-started.md#choose-agents). |

Scope compares normalized paths lexically. A stored `~` in a session's directory is not expanded.

`--days` uses **source freshness**, not conversation timestamps: the file's modification time for
file-backed sessions, and the native update time for database-backed ones. A session you touched
recently but whose conversation is older still counts.

An empty result in `siblings` scope without `--app` adds a `siblings_scope` note naming the parent
directory that was searched and suggesting `--scope all`. Use `--scope all` when the conversation
may have started somewhere else.

## Ranking

Results are grouped by session. A session's score sums its non-overlapping occurrences, weighted
**native title 5, message 3, metadata 2, tool 1**. Only titles the agent stored count as titles; a
title slimetrail derived from the first prompt is shown but never matched. A native title is
searched even when `--kind` excludes the rest.

`--sort recent` orders sessions by their last activity, newest first, breaking ties by score.
`--sort score` orders by score, breaking ties by last conversation timestamp, newest first.
Remaining ties go by agent and session id. Snippets follow the order of the session, with the title
first, not the strength of the match.

## Read the output

Text output prints one block per returned session as soon as its place is final: its `ref`, title
(when there is one), working directory and last update, the occurrence count and score, and labelled
snippets. With the default `--sort recent` the newest matching sessions print first and the search
stops once `--max-results` blocks are out. `--sort score` ranks everything and prints at the end. A
closing `Returned sessions: N` line counts the sessions printed.

An empty search prints `No matches.` A search that could not read every selected source says `search
incomplete`, including when it found nothing in the sources it could read.

On a terminal, the matched text in each snippet is bold and underlined. Redirected output,
`TERM=dumb` and a nonempty `NO_COLOR` print plain text. Terminal control characters and
bidirectional formatting characters are shown as escapes; ordinary Unicode is printed as is.
`--format json` returns the original, unescaped values.

While a search scans sessions the index does not have yet, an interactive terminal shows the first
matching session and snippet as a preview. `--no-preview-snippet` shows only the ref in that
preview; the final results keep their snippets. A broad query over a large unindexed history, or
many sessions with the same timestamp, can take longer to finish.

Closing stdout early, as `| head -n 1` does, stops the search with exit 0; diagnostics still go to
stderr.

## Print only refs

`-l` / `--refs-only` prints only the `ref` (`agent:id`) of each returned session, one per line, in
result order (newest first unless `--sort score`) and capped by `--max-results`. Nothing else goes
to stdout: no footer, and nothing at all when there are no matches. Refs are escaped like other text
output. Diagnostics still go to stderr and the exit code is unchanged. `--max-snippets` and
`--context` have no effect, and combining `-l` with `--format json` is a usage error, since JSON
results already include `ref`.

```sh
slimetrail search -l 'flaky test' --scope all | head -n 1 | xargs -I{} slimetrail read {} --mode log
```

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
