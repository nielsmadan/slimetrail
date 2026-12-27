# Synthetic reader comparison with Slugline

The [reader baseline](2026-12-26-reader-baseline-synthetic.md) and this release build used
Rust 1.100.1 on Darwin arm64. The baseline binary uses the reader code in
`50b54f5f184553b9bcd7aece1f0ca50fdd711ff9`. That checkout added the CLI comparison and
baseline records to `c8d8989` with identical runtime code. The new binary uses index v9 and
Slugline `adb258a0921dd890cb7d05596a8faa0789e07b9a`. The
[standard run](2026-12-26-slugline-synthetic.jsonl) and the [paired measurements](2026-12-26-slugline-paired.jsonl)
identify both binaries by SHA-256.

## Standard workload

```sh
timeout 900 just build
timeout 900 python3 scripts/benchmark.py --per-agent > synthetic.jsonl
timeout 900 python3 scripts/check_benchmark.py synthetic.jsonl
```

The two compact indexes held 400 sessions, 104,000 entries and 96,300 search documents.
Each generator run requested 200 messages in each of 50 sessions per agent. The new cold
index used 314,286,080 bytes, up from 313,270,272. Every measured command exited 0.
The checker verified coverage, incremental reuse and cleanup.

| Operation | Baseline (s) | Slugline (s) |
| --- | ---: | ---: |
| Cold index | 5.376 | 6.290 |
| Warm index | 0.386 | 0.381 |
| Index after a Claude append | 0.270 | 0.475 |
| ASCII literal search | 0.227 | 0.331 |
| Short literal search | 0.296 | 0.638 |
| Non-ASCII literal search | 0.255 | 0.326 |
| Regex search | 0.268 | 0.382 |

Cold index and append each ran once. Each append reparsed one session and reused 399.
Warm index and searches with `--max-snippets 0` report the median of five measurements
after warmup. The new build's warm index runs ranged from 0.348 to 0.912 s.
The baseline and the new standard run took place at different times. The paired measurements
interleave the two binaries to account for variation in background load.

## Paired append and resume

Run every command in both paired sections with `--scope all --format json --time-zone UTC --index-dir INDEX`.
Use separate temporary directories for the standard, header and headerless runs. In each
directory, set `HOME` to its `home` subdirectory, `TMPDIR` to the directory itself and
`SLIMETRAIL_CONFIG` to its `config.toml` containing `coverage = "compact"`. Pass only these
settings, `PATH` and `TZ=UTC`. Use the `before` and `after` subdirectories as `INDEX` for the
baseline and Slugline respectively.

Each measurement includes process startup and JSON output. Alternate which binary runs
first in each pair. The table gives medians of five runs after one warmup, in milliseconds.

| Operation | Baseline (ms) | Slugline (ms) |
| --- | ---: | ---: |
| Index after one Claude append, all 400 sessions | 359.19 | 365.16 |
| Claude `sessions` after append, with header | 18.83 | 18.44 |
| Claude `index` after append, with header | 19.49 | 20.40 |
| Claude `sessions` after append, without header | 31.08 | 32.54 |
| Claude `index` after append, without header | 33.74 | 35.15 |
| Claude `tail` after these appends, with header | 18.89 | 17.70 |
| Claude `tail` after these appends, without header | 29.82 | 32.52 |

Use Python's default `json.dumps` and a trailing newline for each record. For the first row,
call `synthetic(workspace, 50, 200)` from `scripts/benchmark.py` with the standard run directory
as a `pathlib.Path`. Run `index` once per binary. Before each pair, append this record to the
Claude transcript returned by the generator. Each append reparsed one session and reused 399.

```json
{"type": "user", "timestamp": "2026-11-16T00:01:00Z", "message": {"content": "needle changed synthetic source"}}
```

In the other two directories, create `home/.claude/projects/project/long.jsonl` with 8,192
copies of `user`. For the header case, write `header` first.

```python
header = {"type": "system", "sessionId": "long", "cwd": "/fixture/project"}
user = {"type": "user", "message": {"content": "synthetic " + "x" * 1000}}
```

Run `index --agent=claude` once per binary. Append one `user` record before each of six pairs
of `sessions --agent=claude` calls, then before each of six pairs of `index --agent=claude`
calls. Finally time six pairs of `tail claude:long --entries 10`. The two readers saved identical
byte, line and entry counts. The query checkpoints recorded spot checks. The index checkpoints
recorded whole-prefix verification. A missing header
can make discovery scan the transcript even when the prefix check hashes only its ends.

## Paired tail

Each invocation read the last ten entries using `tail AGENT:bench-00000 --entries 10`
on the standard workload after the appends. Each column gives the median of five
measurements after warmup.

| Agent | Baseline (ms) | Slugline (ms) |
| --- | ---: | ---: |
| Antigravity CLI | 18.50 | 21.47 |
| Claude Code | 8.62 | 7.95 |
| Codex | 10.07 | 8.59 |
| Cursor | 15.77 | 15.85 |
| Devin | 94.46 | 90.13 |
| Droid | 9.97 | 9.93 |
| OpenCode | 86.38 | 37.33 |
| Pi | 11.52 | 11.91 |

The longest ordinary-message case exposed a slowdown in an earlier Slugline revision.
For a 69 MB Claude file, the paired median fell from 214.6 ms on `67e4676` to 65.0 ms
on `ab29cfc` when Slugline skipped wrapper detection for text without `<`. The final
comparison below uses the merged fast path.

Use a fourth temporary directory with the same environment plus `SESSION_TRACKER_PROJECTS_DIR`
pointing to its `home/.claude/projects`. Both binaries use the directory's `index` path. For each
row, write `profile.jsonl` directly in the projects directory. Start with the header above with
`sessionId` set to `profile`. Repeat the `user` record with 200 or 1,000 `x` characters for the
ordinary messages. For the tool case, repeat this record.

```python
tool = {
    "type": "user",
    "message": {
        "role": "user",
        "content": [
            {"type": "tool_result", "tool_use_id": "1", "content": "synthetic " + "x" * 16000}
        ],
    },
}
```

All calls to `tail claude:profile --entries 10` returned ten entries and exited 0.

| Claude workload | Baseline (ms) | Slugline (ms) |
| --- | ---: | ---: |
| 32,768 short messages (8.36 MB) | 28.43 | 28.38 |
| 8,192 long messages (8.64 MB) | 15.98 | 14.03 |
| 65,536 long messages (69.14 MB) | 91.11 | 73.70 |
| 4,096 tool results (66.06 MB) | 48.15 | 28.25 |

Median resume times differed by at most 1.5 ms for the 8.6 MB files. On the standard tail
workload, the largest increase was 3.0 ms for Antigravity CLI and the largest decrease was 49.0 ms for OpenCode.

## Repeat measurements

The standard run's single append took 0.475 s. The two binaries ran back to back in
the paired tests. The five-pair median changed from 359 to 365 ms, and the twelve-pair
median changed from 245 to 241 ms. The two headerless cases below retained identical
entry counts and checkpoints throughout.

| Operation | Baseline (ms) | Slugline (ms) |
| --- | ---: | ---: |
| Index after a Claude append, all 400 sessions | 244.74 | 240.78 |
| Warm index, all 400 sessions | 225.52 | 229.43 |
| Claude `sessions` after append, 8,192 messages without a header | 20.68 | 20.68 |
| Claude `sessions` after append, 65,536 messages without a header | 85.14 | 85.19 |

Use fresh copies of the standard and headerless fixtures above. Run 13 pairs per
operation and discard the first pair. For the standard fixture, append before each
pair, then run 13 more pairs of `index` with no further changes. For the headerless
fixtures, use the same `user` record with 1,000 repeated characters. Append one record
before each pair of `sessions --agent=claude`.

The rows prefixed with `earlier_` in the paired record use the same Slugline revision before the final
retry checks. In one series the append medians were 220.55 ms for the baseline and 229.78 ms
for Slugline. In another they were 733.89 and 817.82 ms, with individual runs taking up
to 2 s. The 69 MB headerless case also varied, with earlier medians of 123.84 and 143.49 ms.

## Exclusions and replacements

| Operation | Baseline (ms) | Slugline (ms) |
| --- | ---: | ---: |
| Warm index, 400 short Claude sessions | 23.72 | 23.16 |
| Warm index with one excluded ID | 37.07 | 57.81 |
| Timeline with one excluded ID | 48.77 | 79.70 |
| Index after replacing 80 transcripts | 71.19 | 72.98 |
| Live search after replacing 80 transcripts | 17.77 | 21.07 |

For the first three rows, use 400 files under `home/.claude/projects/project/` named
`sample-00000.jsonl` through `sample-00399.jsonl`. Use the header above with the filename
stem as `sessionId`, followed by six `user` records with an additional `timestamp` field
set to `2026-04-04T00:00:00Z` before `message`. Index once per binary and time ten
pairs of `index --agent=claude`. Repeat with `--exclude-file held.json` using this list.

```json
{"version": 1, "sessions": ["claude:separate"], "paths": []}
```

Time ten pairs of `timeline --agent=claude --exclude-file held.json --since 2026-01-01 --until 2027-01-01`.
The first three rows give the median of nine pairs after warmup. With the list, both readers
reused all 400 sessions. Slimetrail spent about 21 ms more on the warm index and 31 ms
more on the timeline. Each operation checks the list against visible sessions and their
dependencies.

For the last two rows, start with 80 files using the same headers and four `user` records
without timestamps. Index once per binary. Before each pair, replace every file by renaming
a new file over it, alternating between five and four records. Time six pairs of
`index --agent=claude` and six pairs of `search synthetic --agent=claude --max-snippets 0`.
Each index run reparsed all 80 sessions. Each row gives the median of five pairs after warmup.
