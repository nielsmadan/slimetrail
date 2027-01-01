<h1 align="center">Slimetrail</h1>

<p align="center">
  <img src="assets/logo.svg" alt="Slimetrail logo" width="320" height="320">
</p>

<p align="center">
  <a href="https://github.com/nielsmadan/slimetrail/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/nielsmadan/slimetrail/ci.yml?branch=main&label=CI" alt="CI"></a>
  <a href="https://codecov.io/gh/nielsmadan/slimetrail"><img src="https://img.shields.io/codecov/c/github/nielsmadan/slimetrail?label=coverage" alt="Coverage"></a>
  <a href="https://github.com/nielsmadan/slimetrail/releases/latest"><img src="https://img.shields.io/github/v/release/nielsmadan/slimetrail" alt="Latest release"></a>
  <a href="LICENSE"><img src="https://img.shields.io/github/license/nielsmadan/slimetrail" alt="MIT license"></a>
</p>

Search every coding agent's session history from one command.

[Slugline](https://github.com/nielsmadan/slugline) reads sessions from Antigravity CLI, Claude Code,
Codex, Cursor, Devin, Droid, OpenCode and Pi. `slimetrail` keeps a private incremental SQLite index
and lets you search, read, list and time sessions across all eight stores. Use `--format json` for
the [version 1 protocol](docs/user/json.md) in scripts.

```sh
slimetrail search 'connection refused' --scope all
slimetrail search 'connection refused' --agent antigravity --scope all
slimetrail search -e 'timeout' -e 'retry' --scope all
slimetrail search -e 'timeout' -e 'retry' --all-match --not 'rollback'
```

## Installation

Download a binary for macOS (universal) or Linux (x86_64, aarch64) from the [latest
release](https://github.com/nielsmadan/slimetrail/releases/latest), check it against `SHA256SUMS`,
and put it on your `PATH`:

```sh
curl -fsSLO https://github.com/nielsmadan/slimetrail/releases/latest/download/slimetrail-macos-universal
curl -fsSLO https://github.com/nielsmadan/slimetrail/releases/latest/download/SHA256SUMS
grep ' slimetrail-macos-universal$' SHA256SUMS | shasum -a 256 -c
install -m 0755 slimetrail-macos-universal ~/.local/bin/slimetrail
```

Or build from source with Rust 1.89+ and [just](https://github.com/casey/just):

```sh
just install
```

Windows is not supported. See [getting started](docs/user/getting-started.md) for the build options
and where slimetrail finds each agent's sessions.

## Search

```sh
slimetrail search 'connection refused' --scope all
slimetrail search -i 'Result<T>' --agent codex
slimetrail search -w rust --scope all
slimetrail search 'timeout|retry' --regex --agent claude,pi --days 7
slimetrail search 'migration' --app slimetrail --kind message,meta --sort score
slimetrail search 'migration' --human-only --since 2026-11-01 --with-locations
```

A query is a literal substring with smart case: it matches case-sensitively only when it contains an
uppercase letter. `-E` switches to Rust regular expressions, `-w` counts whole words only, and `-i`
/ `-s` force the case mode. Results are grouped by session and ranked by occurrences, with titles
weighted above messages, metadata and tool output.

By default text output streams the newest matching sessions first, each with its `ref`, title,
working directory and highlighted snippets. `-l` prints only the refs, one per line.

| Parameter | Purpose |
| --- | --- |
| `-e PATTERN` / `-f FILE` | Search for any of several patterns. Repeat either flag. Files and stdin (`-f -`) allow 64 KiB per line and 16 MiB total. |
| `--all-match` / `--not PATTERN` | Require every positive pattern or exclude sessions matching the given pattern. |
| `--agent NAME[,NAME…]` | Search only these agents; `all` (default) or `current` (from `AGENT_HARNESS`). |
| `--scope current\|siblings\|subtree\|all` | Sessions from this directory, it and its siblings (default), it and everything below it, or everywhere. |
| `--session REF[,REF…]` | Only these sessions, wherever they ran. |
| `--branch NAME` | Only sessions the agent recorded on this git branch. |
| `--archived include\|only\|exclude` | Keep archived sessions (default), show only them, or leave them out. |
| `--cwd PATH` / `--app TEXT` | Change the target directory, or match a substring of the session's directory. |
| `--days N` | Only sessions whose source changed in the last N days. |
| `--kind message,tool,meta` | Only search these entry kinds. |
| `--role ROLE[,ROLE…]` / `--human-only` | Match exact entry roles or restrict to non-automated user messages. |
| `--since WHEN` / `--until WHEN` | Bound entry timestamps, independently of source freshness. |
| `--with-locations` | Include snippet entry numbers for jumping into a transcript. |
| `--sort recent\|least-recent\|oldest\|first-match\|score` | Last activity newest first (text default) or oldest first, first activity, earliest matching entry, or best match (JSON default). |
| `--max-results N` | Return at most N sessions; default 50. |
| `-c` / `--count` | Print uncapped totals for matching sessions and occurrences. |
| `--color auto\|always\|never` | Control highlighting in text snippets, including redirected output. |
| `--format json` | Print one JSON document; see [JSON output](docs/user/json.md). |

[Searching](docs/user/searching.md) covers matching, ranking, scope and output in full.

## Read, list and summarize

Use a returned `ref` (`agent:id`) to read the session, stream its entries or show its last ones:

```sh
ref=$(slimetrail search -l 'flaky test' --scope all | head -n 1)
slimetrail read "$ref" --mode log
slimetrail read codex:SESSION_ID --around-entry 42
slimetrail read codex:SESSION_ID --max-chars 4000 --offset 4000 --format json
slimetrail entries codex:SESSION_ID --format json
slimetrail tail claude:SESSION_ID -n 20 --format json
slimetrail sessions --scope all
slimetrail timeline --days 7 --time-zone Europe/Berlin
```

Without a window, `read` shows messages by default. `--mode full` adds metadata and reasoning, and
`--mode log` adds tool calls and output. To jump to a search match labelled `[entry 42]`, pass its
ref and `--around-entry 42`. The window includes up to two neighbors on either side and uses log
mode by default. `tail` returns a session's last entries without building or searching the index.
`timeline` groups activity into spans and daily active minutes. See [reading and listing
sessions](docs/user/sessions.md).

## The index

Slimetrail reads agent stores without changing them. Its private index holds transcript text in
`~/.local/share/slimetrail` or `$XDG_DATA_HOME/slimetrail`. The first build of
`index-v10.sqlite3` reads the stores again to pick up Slugline's entry classifications, titles and parent links.

Search reads new and changed sessions directly and updates the index in the background, so a first
search works before any build. `sessions` and `timeline` refresh the index first, inline up to a
time limit; at a terminal they ask before a larger build. On a large history, start with:

```sh
slimetrail index
```

The default `compact` coverage skips reasoning and searches the last 2 KB of each tool result.
Set `coverage = "full"` in `~/.config/slimetrail/config.toml` or run
`slimetrail index --coverage full` to include reasoning and whole tool results. Both modes keep
all entries readable. You can also list additional session folders under `[stores]` in
`config.toml` to search and read several agent homes together. See [the index and
configuration](docs/user/index.md).

## Keep sessions out

To keep slimetrail away from transcripts that must not be opened or copied, list them in a JSON file
and pass it with `--exclude-file`, or set `exclude_file` in the config file:

```json
{"version": 1, "sessions": ["claude:SESSION_ID"], "paths": ["/absolute/file-or-folder"]}
```

```sh
slimetrail forget --exclude-file held.json
slimetrail search 'connection refused' --exclude-file held.json
```

`forget` clears the listed sessions from the index. List both the ref and the file path to keep
a renamed transcript closed. If the index was filled without a list, also run `slimetrail index` with
the list, so that Antigravity [descendants](docs/user/excluding.md#limits) are found.

## Scripts and exit codes

`--format json` prints one versioned envelope with `incomplete`, `diagnostics` and `data`. Exit
**0** means complete (including no matches), **1** means the result may be partial because a
selected source could not be read or indexed in time, and **2** means a usage or fatal error. Invoke
the binary with an argument array rather than through a shell. See [JSON output](docs/user/json.md).

## More

- [User guides](docs/user/overview.md)
- [Contributing](CONTRIBUTING.md) and [developer documentation](docs/overview.md)
- [Security policy](SECURITY.md)
- [MIT license](LICENSE)
