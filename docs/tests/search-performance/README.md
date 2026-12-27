# Search performance procedure

Run when changing discovery, snapshotting, indexing or matching, and compare only like-for-like
datasets and build settings. There is no pass/fail latency threshold. The required incremental
behavior is unchanged sources reused and one changed synthetic transcript reparsed once; incomplete
real-store coverage must be reported alongside timings.

## Prerequisites and execution

Use Python 3.11+ with stdlib SQLite, a Rust toolchain meeting the manifest's MSRV, and `timeout`.
Run from the repository root. Build optimized code first:

```sh
timeout 900 just build
timeout 900 python3 scripts/benchmark.py
```

The default generator creates 50 sessions per agent and 200 message entries per session across
eight supported formats (Antigravity, Claude, Codex, Cursor, Devin, Droid, OpenCode, Pi) in an owned temporary
directory below `.local/`. Every tenth message contains `needle`, the next contains `café`, and the
rest contain ASCII filler. Each session also carries reasoning, tool calls and tool results in the
agent's own record shape. Tool-result lengths follow a seeded, deterministic mix (60% under 1 KB,
30% 1–16 KB, 10% 16–256 KB). Antigravity has a summary database, per-conversation SQLite steps with
protobuf payloads, and full and compact JSONL exports. Cursor has companion JSON metadata. Devin
uses a synthetic
`cli/sessions.db` (WAL) with `sessions`, `message_nodes` and `subagent_heads`; OpenCode uses a
synthetic 2.x `opencode.db` (WAL) with `session_v2`, `session_message`, `session_part` and `kv`.
Antigravity, Cursor, Devin, Droid, OpenCode and Pi have native titles. The repetitive message text and preset
tool-result size mix exercise format handling and text volume.

By default the driver records one cold index, one index warmup and five warm indexes. For each of
OpenCode and Claude that is selected, it also records five agent-only warm inventories. It then
runs a warmup and five measurements each for `needle`, `ed`, `café` and regex `needle|café`. Queries
use `--scope all --max-snippets 0 --format json --time-zone UTC`. If Claude is selected and sources
are synthetic, the driver appends one message to a Claude transcript and records a final
incremental refresh. Keep `--sessions`, `--entries` and `--repeat` consistent when comparing runs.

`just bench` runs this synthetic procedure and validates complete coverage, warm reuse, exactly one
changed-source reparse and cleanup. Scheduled CI retains its aggregate output as an artifact without
a timing threshold.

`--coverage compact|full` (default `compact`) writes `coverage = "…"` to a config file in the owned
workspace and points `SLIMETRAIL_CONFIG` at it, so a real user config is never read or modified.
`--per-agent` additionally runs, after the standard measurements, one cold `slimetrail index
--agent=<agent>` per selected agent into a fresh index and emits one record per agent:
`source_files`, `source_bytes`, `sessions`, `entries`, `cold_ms`, `index_bytes`, exit status,
diagnostic counts and refresh counters. `index_bytes`, here and in the standard run's
`indexed_dimensions`, is the DB plus WAL size after `PRAGMA wal_checkpoint(TRUNCATE)`; that
checkpoint opens only the owned benchmark index, never an agent store. `cold_ms` is OS-cache-warm:
the per-agent pass runs after the standard measurements, which have already read the source files,
so it understates cold disk I/O (notably for `--real`). Each per-agent index is removed right after
its record is emitted. `scripts/check_benchmark.py` validates these records (complete, exit 0,
positive sizes, coverage matching the run).

```sh
timeout 900 python3 scripts/benchmark.py --per-agent --coverage full
```

Real sources require explicit opt-in:

```sh
timeout 900 python3 scripts/benchmark.py --real
```

This captures the existing environment's root overrides and selects all eight agents by default. To
measure only Pi and Devin, use `--real --agents pi devin`. The default per-command deadline is 180
seconds, and the total driver budget is 840 seconds. Larger runs may override `--timeout` and
`--total-timeout`. Set the outer `timeout` above the total budget to leave time for cleanup. The
driver terminates a timed-out child before deleting its workspace. A real run never performs the
changed-source mutation.

## Privacy, capacity and outputs

The index always lives under an owned 0700 `.local/benchmark-*` workspace, never the default XDG
location. Metadata preflight reports only per-agent file counts, byte counts and missing/unreadable
counts, then requires free space of at least `--capacity-factor` (default 12) × discovered source
bytes plus a 2 GiB reserve. This is a conservative heuristic, not a maximum expansion guarantee.
Runtime checks the free-space reserve every half second. Originals are read only by the app's
source/snapshot code; benchmark SQLite connections touch only generated synthetic databases or the
owned index for aggregate counts.

The JSON-lines output includes build hash, platform, dimensions, individual durations, medians, exit
statuses, refresh counters, whitelisted diagnostic-code counts and cleanup proof. Search stdout is
discarded; index stdout is parsed only to retain numeric counters. Stderr messages, paths, session
IDs, titles, entry text and snippets are not emitted or stored. Unknown diagnostic codes are counted
as `other`. Do not replace these safeguards with raw CLI logging on real stores.

Cleanup runs in `finally`, including child failures, deadlines and SIGTERM. SIGKILL or machine loss
cannot run Python cleanup; after verifying that no benchmark process is active, remove only the
abandoned workspace owned by that run. A successful cleanup record must report both `index_exists:
false` and `workspace_exists: false`. Retain only aggregate JSON-lines evidence in run records.

## Interpretation

Durations use `time.monotonic` around a complete CLI invocation. Warm query medians include
discovery and refresh, including a database snapshot and enumeration for each of Devin and
OpenCode when selected. Agent-only inventory timing includes the entire CLI refresh. A cold run
starts with an absent index and leaves OS caches uncontrolled. The driver runs one CLI process at
a time and takes one cold sample and one synthetic mutation sample. Warm queries have a discarded
warmup plus the configured repeat count. Background machine load is uncontrolled. No p95 estimate
is inferred from five samples.

Record hardware/toolchain, binary hash, actual arguments, workload dimensions, status and
diagnostics, and cleanup evidence. An exit-1 measurement is useful timing for incomplete coverage,
not a successful full-corpus run. A deadline is a timed-out attempt, not a slow completed
measurement. Code snapshots can be identified by the binary hash when the repository has no commit
yet.

## Recorded runs

- [2026-12-27 synthetic comparison](runs/2026-12-27-slugline-0.6.0-synthetic.md) covers
  the published Slugline 0.6.0 crate and index v10 with paired append, resume and tail
  measurements against the same reader baseline.
- [2026-12-26 synthetic comparison](runs/2026-12-26-slugline-synthetic.md) covers the Slugline
  migration, with paired append, resume and tail measurements against the
  [reader baseline](runs/2026-12-26-reader-baseline-synthetic.md).

The 2026-11-30 run measures hybrid search on synthetic data. The 2026-11-28 run is the real-corpus
search-latency baseline. The 2026-11-24 runs remain the build-cost baselines.

- OpenCode 2.x cold builds under compact and full coverage supplied OpenCode's first-build
  estimate defaults. [2026-12-02 real OpenCode per-agent
  measurements](runs/2026-12-02-opencode-per-agent-real.md)
- Hybrid search with a held writer lock, a cold index and a frequent literal. [2026-11-30 synthetic
  search measurements](runs/2026-11-30-hybrid-synthetic.md)
- Streaming search on index v5 compared literal, very common and regex searches against the v3
  baseline in each output mode, and timed the all-agent cold build. [2026-11-28 streaming search on
  index v5, real corpus](runs/2026-11-28-streaming-v5-real.md)

The 2026-11-24 v3 runs covered seven agents, including OpenCode. They predate separately stored
tool-result tails, `secure_delete=FAST` with incremental vacuum, chunked append verification and the
removal of OpenCode. The six agents in the 2026-11-16 v2 all-agent runs included OpenCode and
predated Devin support.

- V3 measured each of seven real stores under compact and full coverage. These measurements supplied
  the first-build estimate defaults for the six other agents supported at the time. [2026-11-24 real per-agent
  cold builds](runs/2026-11-24-per-agent-real.md)
- V3 generated 350 sessions across seven agents, with reasoning, tool calls and tool results under
  both coverages. [2026-11-24 synthetic per-agent
  measurements](runs/2026-11-24-per-agent-synthetic.md)
- The final v2 synthetic run used six agents and generated messages only. It recorded five warm
  samples and verified cleanup after the final fallback-query fix. [2026-11-16 final-build synthetic
  measurements](runs/2026-11-16-final-synthetic.md)
- The final v2 six-agent real cold build timed out at 900 seconds. [2026-11-16 final-build real
  all-agent attempt](runs/2026-11-16-final-real-all.md)
- The final v2 real subset completed for Pi and OpenCode. [2026-11-16 final-build real Pi/OpenCode
  subset](runs/2026-11-16-final-real-subset.md)
- An intermediate v2 build recorded bundled-engine candidate plans and VM steps, plus a bounded
  long-session child-key comparison. [2026-11-16 earlier corrected v2 synthetic
  measurements](runs/2026-11-16-synthetic-v2.md)
- The earlier synthetic baseline used 300 sessions and 60,000 entries across six agents. [2026-11-16
  synthetic baseline](runs/2026-11-16-synthetic.md)
- The earlier six-agent real cold builds timed out and removed their indexes. [2026-11-16 real
  all-agent attempt, 180-second deadline](runs/2026-11-16-real-180.md), [2026-11-16 real all-agent
  attempt, 900-second deadline](runs/2026-11-16-real-900.md)
- The earlier Pi/OpenCode subset completed cold, warm and fallback measurements for 371 sessions and
  removed its index. [2026-11-16 real Pi/OpenCode subset](runs/2026-11-16-real-subset.md)
