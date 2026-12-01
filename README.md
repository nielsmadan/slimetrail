# slimetrail

Read and search local coding-agent sessions from Claude Code, Codex, Cursor, Devin, Droid and Pi. A Rust CLI normalizes their supported formats into a private incremental SQLite index. Agent stores are read-only. Search checks the index and reads new or changed sessions directly. It updates the index in the background. Use `slimetrail index` to build it explicitly. See [stores and index](#stores-and-index).

## Build and install

Rust 1.89 or newer is required (edition 2024); development uses the toolchain pinned in `rust-toolchain.toml`. SQLite is bundled. The implementation uses Unix filesystem permissions and locks; CI runs on macOS and Linux. Windows is not supported. Release automation builds macOS/Linux binaries; Homebrew distribution is separate.

```sh
timeout 900 just build
./target/release/slimetrail --help
timeout 900 just install
```

`just install` installs into Cargo's installation directory (normally `~/.cargo/bin`) and replaces an existing binary even when the package version is unchanged. Add that directory to `PATH`. For a custom prefix, use `CARGO_INSTALL_ROOT=/path/to/prefix timeout 900 just install`; the binary goes in that prefix's `bin`. Use the same environment override with `just uninstall` to remove it. The shell examples require `timeout`; install coreutils if it is unavailable.

Run `just` to list commands. `just setup` installs pinned analysis tools and Git hooks, fetches locked dependencies and runs `just doctor`. `just check` runs formatting, lint, tests and a secret scan; `just check-all` adds dependency, workflow and documentation checks. `just build` builds the host binary; `just build-release` assembles cross-platform release artifacts. See [development and releases](docs/development-and-releases.md) for prerequisites, coverage, benchmarks and `just release`.

## Use

```sh
slimetrail search 'connection refused' --scope all
slimetrail search -i 'Result<T>' --agent codex
slimetrail search -w rust --scope all
slimetrail search 'timeout|retry' --regex --agent claude,pi --days 7
slimetrail search 'migration' --app slimetrail --kind message,meta --sort score
ref=$(slimetrail search -l 'flaky test' --scope all | head -n 1) && [ -n "$ref" ] && slimetrail read "$ref" --mode log
slimetrail sessions --scope all --format json
slimetrail read codex:SESSION_ID --mode log --max-chars 4000 --format json
slimetrail read codex:SESSION_ID --mode log --offset 4000 --max-chars 4000 --format json
slimetrail entries codex:SESSION_ID --format json
slimetrail timeline --since 2026-11-01 --until 2026-11-15 --scope all --time-zone Europe/Berlin
slimetrail index --agent all --format json
```

Use a returned `ref` as the exact `agent:id` for `read` or `entries`. Both check the source for that session and can open it immediately, even while the index writer is busy. `read` defaults to messages (`lite`); `full` includes metadata/reasoning and `log` includes tools too. JSON read responses expose `next_offset`; offsets count Unicode scalar values, not bytes. Text read stdout contains only the requested transcript slice. A truncated text page prints `Transcript truncated; continue with --offset N` to stderr; the final page prints no continuation notice. Keep the same read mode when continuing.

`--agent` selects which agents' stores to use, as a comma-separated list or by repeating the flag; without it, all six agents are used. Values are `claude`, `codex`, `cursor`, `devin`, `droid`, `pi`, `all`, and `current`, which adds the agent named by `AGENT_HARNESS` and accepts one of the six names regardless of case. The CLI validates `--agent current` before writing to the index or the coverage config. Agent selection is separate from `--scope`: `--agent all` does not widen the directories searched. Missing or inaccessible selected stores make a response incomplete; stderr identifies their agent and source. Unselected unavailable stores do not abort a healthy selection. Select the agents installed on your machine with `--agent` to avoid those diagnostics. slimetrail 0.1.0 used one flag per agent (`--codex`, `--all`, `--current`); those now fail with a message naming the `--agent` replacement.

Search defaults to **literal substring** matching with smart case: a query containing an uppercase letter matches case-sensitively, any other query case-insensitively. `-i`/`--ignore-case`, `-s`/`--case-sensitive` and `-S`/`--smart-case` choose the case mode, `-F`/`--fixed-strings` and `-E`/`--regex` choose literal or Rust regular-expression matching (no look-around or backreferences), and within each group the last flag wins. `-w`/`--word-regexp` counts only whole-word matches, and `-l`/`--refs-only` prints only the returned refs. Put `--` before a query that starts with `-`. There is no fuzzy or semantic search. Results are grouped by session and ranked by non-overlapping occurrences: title 5, message 3, metadata 2, tool 1. Only native titles contribute title matches; a title derived from a prompt is display-only. See [search and compatibility details](docs/compatibility.md#search-and-read) for the exact rules.

The default scope is `siblings`: the current directory and sessions whose cwd has the same parent. `--scope current` requires the same cwd; `--scope all` includes sessions with unknown cwd. `--cwd` changes the target directory, with `~` expanded at the CLI boundary. `--app` is a case-insensitive substring of stored cwd and overrides scope selection. An empty search, `sessions` or `timeline` result in `siblings` scope (the default) without `--app` adds an informational `siblings_scope` diagnostic naming the parent directory searched and suggesting `--scope all`; it is left out while the index is known to be missing sessions. Search and sessions `--days` filters by source freshness, not conversation timestamps.

Search defaults: `--max-results 50`, `--max-snippets 3`, `--context 160`, `--sort recent` for text and `--sort score` for JSON, `--kind all`. Read defaults: `--mode lite`, `--offset 0`, `--max-chars 200000`. Timeline requires `--since` or positive `--days`, accepts `--until`, and defaults to `--idle-minutes 30`. Global flags are accepted around the subcommand, but cwd/app/date/kind filters do not narrow an explicit `read`/`entries` reference; `--agent` must still agree with that reference. `index` refreshes selected agents without applying those query filters.

Search text output streams one block per returned session as soon as its place is final: its full reference, available title, cwd and last update time, occurrence count, score and labelled snippets. With the default `--sort recent` the newest matching sessions print first and the search stops once `--max-results` blocks are out; `--sort score` ranks the whole result and prints it at the end. A closing `Returned sessions: N` line counts returned sessions after the result limit. Empty searches say `No matches.`; partial searches explicitly say `search incomplete`, including when no matches were found in available sources. Terminal controls and bidirectional formatting controls are escaped for display, with ordinary Unicode preserved. With `-l`/`--refs-only`, stdout holds only the returned refs, one per line, newest first by default. Closing stdout early, as `| head -n 1` does, stops the search; diagnostics still go to stderr and the exit code is 0. Use `--format json` for automation and original unescaped field values, and pass `-i` or `-s` explicitly rather than relying on smart case.

On terminal stdout, the occurrence behind each snippet appears in bold, underlined text. Redirected stdout, `TERM=dumb`, and a nonempty `NO_COLOR` such as `NO_COLOR=1` select plain text.

## Stores and index

The default index is `$XDG_DATA_HOME/slimetrail`, falling back to `~/.local/share/slimetrail`. `--index-dir PATH` overrides it. The index contains transcript text and should be treated as sensitive. Its directory must be mode 0700 and its files must be mode 0600. Existing insecure destinations, symlink destinations and overlap with source roots are rejected. The current private index is `index-v5.sqlite3`. It runs in WAL mode with `index-v5.sqlite3-wal` and `index-v5.sqlite3-shm` sidecars.

After upgrading from v4 or v3, search can scan the sources while the new index builds. CLI JSON uses version 1. Slimetrail keeps the older index and its sidecars while v5 is empty or unbuilt, so both versions can occupy disk space. Once v5 has a visible published session, a later index open prunes the older index if it can acquire the exclusive lifecycle lock.

Concurrent slimetrail processes share an index. Reads run side by side and one process at a time refreshes. `sessions` and `timeline` can wait up to 5 s for another refresh. After that the command answers from the last published index with exit 1 and a `refresh_in_progress` diagnostic. `slimetrail index` waits for the other refresh to finish. Stop all slimetrail processes before manually deleting an index.

Search reads one index snapshot and checks the selected stores for changes. New sessions and rewritten transcripts are searched directly. For supported append-only transcripts it searches just the new tail alongside the indexed prefix. Once search has released its read snapshot, the CLI schedules a background refresh for the agents with pending changes. A busy or interrupted worker leaves the source data searchable on the next invocation.

Search previews matches from newly selected stores even when other stores already have an index. It checks recently modified unindexed transcripts first. An interactive terminal shows the first matching session and snippet while the scan continues. Pass `--no-preview-snippet` to show only the ref in that preview. The final results retain their usual snippets. Final text and JSON results use the requested sort order. A broad query, large unindexed history, or large group of tied timestamps can take longer to finish. Failed source reads yield an incomplete result.

`sessions` and `timeline` refresh the index before answering, up to an estimated cost. Before indexing any session, a query estimates how long each selected agent's pending work will take, from its source bytes and the measured or learned indexing rate, and admits agents smallest first while the total stays within the limit. Agents over the limit are left alone. An agent with an earlier build answers from that build; one without contributes nothing. Each gets an `index_required` diagnostic and the query exits 1. When nothing selected has data to answer from (no admitted agent has pending sessions and no selected agent was built before), the result is the command's empty data shape with those diagnostics. The limit is 20 s for scripts, `--format json` and runs with `CI` set. It is 120 s at a terminal (stdin and stderr are TTYs), where admitted work shows a progress line on stderr. At a terminal, the command runs once and answers directly when every selected agent's pending work fits the limit together. If their combined pending work is over it, the command stops before indexing anything or printing a result and asks, showing the session count, log size and projected index size and time. If no agent has been built yet and the config does not set `coverage`, the prompt offers `compact` or `full` (`y` picks compact) and saves the choice. Otherwise it shows only the coverage the index will use, and, when the config asks for a different one, says so and that `slimetrail index` rebuilds it. Answering yes runs the command again, building inline with progress; no, an empty answer or end of input runs it again under the 120 s limit as described above, building only the agents that fit, with `index_required` for the agents left out. A query that finds another process refreshing, or an unfinished coverage rebuild, never prompts; it answers from the last published index with exit 1. `slimetrail index` always builds everything selected, whatever the estimate; when stderr is a terminal it shows progress (including a coverage rebuild) and says when it is waiting for another refresh. On a large first run, start with `slimetrail index`.

Environment precedence is highest first; empty strings are ignored, and Cursor overrides also trim whitespace. `~` below describes the captured `HOME`; native environment path values are used as paths, not shell-expanded strings.

| Store | Root precedence |
| --- | --- |
| Claude projects | `SESSION_TRACKER_PROJECTS_DIR` → `CLAUDE_CONFIG_DIR/projects` → `~/.claude/projects` |
| Codex sessions | `CODEX_SESSIONS_DIR` → `CODEX_HOME/sessions` → `~/.codex/sessions`; plain `.jsonl` and compressed `.jsonl.zst` rollouts |
| Codex native archive | `CODEX_HOME/archived_sessions` → `~/.codex/archived_sessions` |
| Codex title index | Sibling `session_index.jsonl` of `CODEX_SESSIONS_DIR` when set; otherwise `CODEX_HOME/session_index.jsonl` → `~/.codex/session_index.jsonl` |
| Cursor transcripts | `CURSOR_DATA_DIR/projects` → `~/.cursor/projects` |
| Cursor chats | `CURSOR_CONFIG_DIR/chats` → `XDG_CONFIG_HOME/cursor/chats` → `~/.cursor/chats` |
| Devin SQLite | `DEVIN_SESSIONS_DIR/cli/sessions.db` → `XDG_DATA_HOME/devin/cli/sessions.db` → `~/.local/share/devin/cli/sessions.db` |
| Droid | `(FACTORY_HOME_OVERRIDE or HOME)/.factory/sessions` |
| Pi | `PI_SESSIONS_DIR` → `PI_CODING_AGENT_SESSION_DIR` → `PI_CODING_AGENT_DIR/sessions` → `~/.pi/agent/sessions` |
| Optional ringleader archive | `(XDG_DATA_HOME or ~/.local/share)/ringleader/archive`; recognized Claude, Codex, Cursor, Droid and Pi transcripts, each read as its own agent's archived session |

Each distinct set of effective roots, including the Codex title index and ringleader archive paths, has its own index namespace and cached rows. Old namespaces remain until the index is removed. Droid companion settings participate in invalidation. A change to a session's own title in the Codex title index invalidates that session. A grown Claude, Codex, Droid or Pi transcript parses only its new tail. Devin query refreshes reparse sessions whose change key has changed. Devin discovery enumerates a private snapshot of the database to establish inventory completeness, even when the database is unchanged.

Search coverage is set in `config.toml`. Its location is `SLIMETRAIL_CONFIG` if set, otherwise `$XDG_CONFIG_HOME/slimetrail/config.toml`, falling back to `~/.config/slimetrail/config.toml`. The file accepts one key, `coverage = "compact"` (the default) or `"full"`. Any other key, an invalid value or invalid TOML is a fatal exit 2 that names the file. `compact` skips reasoning and searches only the last 2 KB of each tool result; everything stays readable. `full` searches everything except Claude `toolUseResult` text that duplicates the same record's tool result. `slimetrail index --coverage full` (or `compact`) saves the preference and writes through a symlinked config to its target. It replaces invalid config contents and drops comments. A coverage change rebuilds search documents from the entries already in the index. The command also refreshes the selected stores, including the first build of a fresh index. Queries keep using the index's coverage until `slimetrail index` reconciles it. When the config does not set `coverage`, compact searches carry an informational `search_coverage` diagnostic; when the configured coverage (compact if unset) differs from the index's, searches carry an informational `coverage_mismatch`. Neither changes the exit status. See [coverage details](docs/compatibility.md#search-and-read).

## Integrate

The external interface is the CLI's [version-1 JSON protocol](docs/json-protocol.md), including exit status and incomplete diagnostics. Python consumers should invoke the binary with an argument array and parse JSON. There is no Python import API or PyO3 binding. Rust modules expose functions for the CLI and internal integration, but are not a separately stable external API promise.

Exit **0** means complete (including no matches), **1** means partial source coverage, and **2** means usage or fatal runtime failure. JSON stdout is machine-readable; diagnostics also go to stderr. A result with `incomplete: true` can contain useful data, or no data if the requested session could not be established.

Read [architecture and privacy](docs/architecture.md), [supported formats and finite compatibility differences](docs/compatibility.md), [consumer boundaries and migration references](docs/integrations.md), and [performance limitations and measurements](docs/performance.md). Token usage/cost, native-store mutations, consumer migrations and a daemon are outside v1.
