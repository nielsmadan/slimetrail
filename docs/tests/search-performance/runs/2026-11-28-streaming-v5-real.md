# 2026-11-28 streaming search on index v5, real corpus

Purpose: compare end-to-end search latency before and after streaming search and index v5 (folded FTS text, no case-insensitive non-ASCII candidate union, two-phase retrieval). This is one user's corpus on one machine: a labelled stress case, not a typical distribution.

- Baseline: commit `325d931` (index v3), built from `git archive` with `cargo build --release`; SHA-256 `0218c91192a397f4255a1852151d0ecff128052dbf0ceaa089485f21cff8b425`. It ran against an APFS clone of the live v3 index (16,025,305,088 bytes), so its refreshes never touched the live index.
- Change: the streaming-search change on top of `325d931`, before it was rebased onto the OpenCode removal, which took version 4; the measured binary therefore wrote this format as `index-v4.sqlite3`. SHA-256 `0f5138317bb63966712c4d989648a79f1eeb1b32f698cc8609a169ae3440d78b`. It ran against an index built from scratch by `slimetrail index` into a separate `--index-dir`: 18,483 sessions, 1,852,226 search documents, 15,966,351,360 bytes, compact coverage, 1,498.6 s wall for the all-agent cold build.
- Apple M1 Max, 64 GB, macOS 27.2.1; Rust 1.99.0. No build or test ran during the samples; unrelated background load and active agent sessions writing transcripts were uncontrolled.

Each query ran as `slimetrail --index-dir DIR --scope all search QUERY [OUTPUT FLAGS]`, twice in a row (a0, a1), from a Python driver that timed the first stdout byte and process exit. Every sample includes the query's own refresh. Refresh alone, measured with `sessions --scope all --format json`, took 4.61 s / 1.71 s for the baseline and 2.73 s / 1.84 s for the change. The first baseline sample absorbed transcript changes since the clone was taken (it reported `index_required` for part of them). Queries: `ikea` (327 FTS matches), `error`, `the` (about 740,000 matching documents) and the regex `ike[a]` with `-E`, which takes the scan path in both builds. [All samples](2026-11-28-streaming-v5-real.jsonl) are retained; they record timings, byte counts and diagnostic codes only.

| Binary | Query | Output | First byte s (a0 / a1) | Total s (a0 / a1) |
| --- | --- | --- | ---: | ---: |
| head | ikea | text-default(score) | 96.17 / 59.68 | 96.17 / 59.69 |
| head | ikea | text-recent | 60.47 / 62.75 | 60.48 / 62.76 |
| head | ikea | json | 60.34 / 22.07 | 60.34 / 22.08 |
| head | error | text-default(score) | 53.94 / 64.57 | 53.94 / 64.58 |
| head | error | text-recent | 63.28 / 76.52 | 63.28 / 76.53 |
| head | error | json | 65.64 / 60.99 | 65.64 / 61.00 |
| head | the | text-default(score) | 77.57 / 70.29 | 77.58 / 70.29 |
| head | the | text-recent | 73.23 / 67.14 | 73.24 / 67.14 |
| head | the | json | 61.50 / 74.45 | 61.51 / 74.46 |
| head | regex | text-default(score) | 66.12 / 68.87 | 66.12 / 68.87 |
| head | regex | text-recent | 65.28 / 68.06 | 65.28 / 68.07 |
| head | regex | json | 64.40 / 63.74 | 64.40 / 63.74 |
| new | ikea | text-default(recent) | 7.02 / 2.00 | 7.15 / 2.03 |
| new | ikea | text-score | 1.66 / 1.71 | 1.66 / 1.72 |
| new | ikea | json | 1.71 / 1.93 | 1.72 / 1.93 |
| new | error | text-default(recent) | 12.33 / 2.02 | 13.40 / 2.28 |
| new | error | text-score | 35.86 / 8.54 | 35.86 / 8.55 |
| new | error | json | 7.07 / 6.54 | 7.07 / 6.54 |
| new | the | text-default(recent) | 4.90 / 2.93 | 5.71 / 3.36 |
| new | the | text-score | 27.12 / 24.05 | 27.12 / 24.05 |
| new | the | json | 27.87 / 24.20 | 27.87 / 24.20 |
| new | regex | text-default(recent) | 4.52 / 6.98 | 33.91 / 24.99 |
| new | regex | text-score | 32.60 / 55.83 | 32.60 / 55.83 |
| new | regex | json | 57.05 / 58.29 | 57.05 / 58.29 |

## Reading

- Literal searches went from 55–97 s before the first output on the baseline to 1.7–12.3 s with the change for every output mode of `ikea` and `error`, and for the default text of `the`. Most of the baseline cost was verifying every non-ASCII document for each case-insensitive literal.
- Ranked output still visits every candidate. For `the` that means 24–28 s for `--sort score` text and for JSON. The newest-first default printed its first block after 2.9–4.9 s and finished after 3.4–5.7 s, because it stops at `--max-results`.
- The regex scan path is unchanged in kind: 57–58 s for JSON and 33–56 s for score text on the change, against 64–69 s on the baseline. Newest-first text printed its first block after 4.5–7.0 s and finished in 25–34 s.
- The two binaries ran one after the other against different index files, so the differences mix in background load. Run-to-run variance is large (for example, baseline `ikea` JSON took 60.3 s and then 22.1 s).
