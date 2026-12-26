# Synthetic baseline before the reader migration

Baseline commit `c8d898973b031bc419d9d63c3b34aed88b142935` (0.5.0), release build on
Darwin arm64. The compact-coverage workload generated 50 sessions per agent across all
eight agents with 200 requested messages per session. The cold index held 400 sessions,
104,000 normalized entries and 96,300 search documents.

```sh
timeout 900 just build
timeout 900 python3 scripts/benchmark.py --per-agent > synthetic.jsonl
python3 scripts/check_benchmark.py synthetic.jsonl
```

| Operation | Wall time (s) |
| --- | ---: |
| Cold index | 5.376 |
| Warm index | 0.386 |
| Index after one Claude transcript append | 0.270 |
| ASCII literal search | 0.227 |
| Short literal search | 0.296 |
| Non-ASCII literal search | 0.255 |
| Regex search | 0.268 |

Warm index and search times are medians of five measured runs after warmup. Cold index
and append each ran once. The append refreshed one session and reused 399. Search used
`--max-snippets 0`.

The [recorded samples](2026-12-26-reader-baseline-synthetic.jsonl) include cold indexing
measurements for each agent and report successful workspace cleanup. Every measured command
exited 0. The synthetic benchmark checker passed.
