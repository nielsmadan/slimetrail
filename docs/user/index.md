# The index and configuration

- [Where the index lives](#where-the-index-lives)
- [How search stays current](#how-search-stays-current)
- [Refreshes before answering](#refreshes-before-answering)
- [Build the index explicitly](#build-the-index-explicitly)
- [Choose search coverage](#choose-search-coverage)
- [Several slimetrail processes](#several-slimetrail-processes)
- [Upgrades and disk space](#upgrades-and-disk-space)

Slimetrail never writes to an agent's store. It reads them and keeps its own SQLite index of the
normalized sessions, which it can always rebuild from the stores.

## Where the index lives

The index directory is `$XDG_DATA_HOME/slimetrail`, falling back to `~/.local/share/slimetrail`;
`--index-dir PATH` overrides it. The current index file is `index-v8.sqlite3`, kept in WAL mode with
`index-v8.sqlite3-wal` and `index-v8.sqlite3-shm` beside it.

The index contains transcript text, so treat it as sensitive. Its directory must be mode 0700 and
its files mode 0600. Slimetrail refuses an existing destination with looser permissions, a symlinked
destination, and one that overlaps a session store.

## How search stays current

Search reads one snapshot of the index and checks the selected stores for changes as it goes. New
sessions and rewritten transcripts are searched directly from the store. For a transcript that only
grew, it searches the new tail alongside the indexed part. When the search is done and has released
its snapshot, slimetrail starts a background update of the index for the agents that had changes. If
that update is interrupted or another process is busy, the next search reads the same changes from
the stores again, so nothing is missed.

A search on a fresh machine therefore works without building anything first. It checks recently
modified transcripts first, but a broad query over a large unindexed history can take a while.

## Refreshes before answering

`sessions` and `timeline` bring the index up to date before they answer, within a time limit. Before
indexing anything, slimetrail estimates how long each selected agent's pending work will take, from
the size of its changed sources and the indexing rate measured on your machine, and admits agents
smallest first while the total fits:

- **Scripts, `--format json` and runs with `CI` set** get 20 s. Agents that do not fit are left as
  they were and get an `index_required` note giving the pending sessions, log size, and estimated
  time and index size. An agent that was indexed before answers from that build; one that never was
  contributes nothing. The command exits 1.
- **A terminal** (stdin and stderr are both terminals) gets 120 s and shows progress on stderr. If
  everything selected fits, the command builds and answers. If not, it stops before indexing
  anything and asks, showing the session count, log size, projected index size and time. On a fresh
  index without a `coverage` setting, the prompt also offers `compact` or `full` (`y` picks compact)
  and saves your choice. Yes builds everything with progress; no, an empty answer or end of input
  builds only the agents that fit, as for scripts.

A command that finds another process refreshing, or an unfinished coverage change, never prompts: it
answers from the last completed index with exit 1.

## Build the index explicitly

```sh
slimetrail index
slimetrail index --agent claude,codex --format json
```

`slimetrail index` always builds everything selected, whatever the estimate. On a terminal it shows
progress and says when it is waiting for another process. Start with it on a large first run. It
refreshes the selected agents without applying `--scope`, `--app`, `--days`, `--kind`, `--branch` or
`--archived`.

A transcript that only grew is parsed from where the last parse stopped. Query refreshes check a
sample of the already-indexed part for changes; `slimetrail index` checks all of it, and also
checks content hashes to catch in-place edits to Devin and OpenCode sessions that leave their
change keys untouched. See [append mode](../architecture.md#append-mode) and [database change
keys](../architecture.md#database-change-keys).

## Choose search coverage

Coverage decides how much text is searchable. It is set in `config.toml`: `SLIMETRAIL_CONFIG` if
set, otherwise `$XDG_CONFIG_HOME/slimetrail/config.toml`, falling back to
`~/.config/slimetrail/config.toml`.

```toml
coverage = "full"
```

| Coverage | Searches |
| --- | --- |
| `compact` (default) | Everything except reasoning and the part of each tool result before its last 2 KB |
| `full` | Everything except Claude `toolUseResult` text that repeats the same record's tool result |

Both coverages keep all text readable with `read` and `entries`. On large histories, compact builds
run several times faster and produce much smaller indexes; see [performance](../performance.md).

The file accepts only `coverage` and [`exclude_file`](excluding.md). Any other key, another value or
invalid TOML is a fatal error (exit 2) that names the file. So is a file that `SLIMETRAIL_CONFIG`
names but that does not exist, or a `config.toml` that is a symlink to nothing: it might have named
an exclusion list. Without a `config.toml` in the default place, the defaults apply.

`slimetrail index --coverage full` (or `compact`) saves the setting, writing through a symlinked
config to its target. It keeps `exclude_file` and drops comments. It replaces an invalid value of
`coverage`, but only in a file that is valid TOML and has no other key. Any other invalid file might
name an exclusion list, so it leaves the file alone and exits 2. It then rebuilds the
searchable text from what is already indexed, without rereading transcripts, and refreshes the
selected stores.

Coverage applies to the whole index and changes only through `slimetrail index`. Other commands keep
using the index's coverage and add a `coverage_mismatch` note when the config asks for the other
one. If a coverage rebuild is interrupted, `sessions` and `timeline` report
`coverage_rebuild_pending` and exit 1, and search scans the stores directly, until the next
`slimetrail index` restarts the rebuild.

## Several slimetrail processes

Concurrent slimetrail processes share an index: reads run side by side, and one process at a time
updates it. `sessions` and `timeline` wait up to 5 s for another update, then answer from the last
completed index with exit 1 and a `refresh_in_progress` note. `slimetrail index` waits for the other
update to finish. Search never waits for it.

Stop every slimetrail process before deleting an index by hand. A deleted index is rebuilt from
scratch, subject to the same limits.

## Upgrades and disk space

Version 8 rebuilds the index because adding the Antigravity CLI store root changes the namespace
for each set of roots. Search can scan the stores while the v8 index builds. An older
index stays on disk until v8 holds at least one published session and a later run can take the
exclusive lifecycle lock to remove it, so for a while both can take space. Newer index versions are
removed only when slimetrail [clears excluded sessions](excluding.md) from the index.

The index holds the original entry text plus search postings. On one large history it was 0.09–1.45
× the size of each agent's sessions in compact coverage and 0.09–3.15 × in full; check free space
before indexing large stores. Each distinct set of store roots, for example after changing
`CODEX_HOME`, gets its own namespace in the index; old namespaces stay until the index is deleted.
