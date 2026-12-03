# 2026-12-02 real OpenCode 2.x per-agent cold builds, compact and full coverage

Purpose: replace OpenCode's first-build estimate defaults, which came from the old 1.x reader in the [2026-11-24 run](2026-11-24-per-agent-real.md), with a measurement of the 2.x reader. One user's store on one machine: a labelled stress case, not a typical distribution. Each coverage ran as its own invocation against index v6:

```sh
python3 scripts/benchmark.py --real --agents opencode --per-agent --coverage COVERAGE --repeat 1
```

The build has SHA-256 `9cb045f52640c8d5e074bb91f2e0f4ec98cdddb490e2365b3aff4ecce2ca5cc8`. Apple M1 Max, Darwin arm64; Rust 1.99.0. Background load was uncontrolled. [All aggregate samples and cleanup evidence](2026-12-02-opencode-per-agent-real.jsonl) are retained.

## Per-agent cold index (`slimetrail index --agent opencode` into a fresh index)

Source bytes are the metadata inventory of the store: `opencode.db` with its sidecars plus about 0.2 MB of migrated 1.x `storage/` files. Index bytes are the database plus WAL after a TRUNCATE checkpoint. Cold ms is the per-agent record's `cold_ms`, as in the 2026-11-24 table.

| Coverage | Sessions | Entries | Source bytes | Cold ms | Index bytes | Bytes/ms | Index/source |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Compact | 543 | 23,575 | 195,542,474 | 5,857 | 149,291,008 | 33,386 | 0.76 |
| Full | 543 | 23,575 | 195,542,474 | 12,691 | 264,593,408 | 15,408 | 1.35 |

`src/index/estimate.rs` uses `rate(33_000, 0.76)` for compact and `rate(15_000, 1.35)` for full: bytes/ms rounded down to the thousand and the ratio to two decimals, as for the other agents. The 1.x reader measured 63,926 bytes/ms and a 0.36 ratio on 251 sessions; the 2.x reader indexes twice the sessions, splits each tool part into a call and a result entry, and hashes every row it reads.

## Warm refresh (one sample each after a warmup)

| Coverage | Warm index s | Warm OpenCode inventory s |
| --- | ---: | ---: |
| Compact | 0.843 | 0.799 |
| Full | 0.808 | 0.731 |

Both steps run `slimetrail index`, so they reuse all 543 sessions and include the full content-hash verify sweep as well as the per-session aggregate pass over `session_message` and `session_part`. The aggregate pass reads every row because OpenCode has no index on `time_updated`; a query refresh runs only that pass, not the verify sweep.

Every invocation exited 0 with complete coverage and no diagnostics. Each run removed its private workspace and reported `index_exists: false`, `workspace_exists: false`. No source IDs, text, snippets or paths appear in the retained evidence; no original database was opened through benchmark SQLite tooling, no source was mutated and the default XDG index was not used.
