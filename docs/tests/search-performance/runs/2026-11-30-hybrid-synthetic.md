# Hybrid search with fresh writes

Measured on 2026-11-30 on an Apple M1 Max using a release build, rustc 1.99.0 and compact coverage. The corpus started with 18,482 generated Claude JSONL transcripts of 100 messages each and one Devin SQLite session. The initial synchronous build took 119.46 s. All commands selected Claude and Devin with `--scope all`. Filesystem caches and machine load were uncontrolled.

| Workload | Timing |
| --- | --- |
| Previously indexed corpus, unique literal in three fresh writes, complete JSON | 20 trials. Median 0.387 s, nearest-rank p95 0.585 s, maximum 1.077 s |
| Empty index, unique literal in the newest file, interactive text | First matching preview 2.734 s, ordered result 6.132 s, command complete 6.134 s |
| Frequent literal, 100 sessions with distinct recent timestamps, first ordered text hit, limit 5 | 2.119 s, 0.431 s, 0.412 s in consecutive runs |
| Frequent literal, same activity timestamp across all matching sessions, first ordered text hit, limit 5 | 22.347 s in one run before the recent-session scan optimization |

For each freshness trial, append the same new literal to a previously indexed Claude transcript, create a second Claude transcript and commit the literal to the main chain in Devin's SQLite database. Hold an exclusive lock on `writer.lock`, run `--format json search <literal> --sort recent`, then release the lock. Compare the complete result data, including scores, counts, snippets and order, with the previous CLI after synchronous refresh. All 20 first searches returned all three sessions and matched the reference. Separate trials checked deletion and rewrite suppression, plus a hit spanning an indexed prefix and a new tail.

The cold run used a separate empty index and a pseudo-terminal. It measured from process start to the preview, the sorted stdout hit and process exit, with a background refresh running. The frequent literal appeared in approximately 1.85 million documents. Breaking the recency tie allows early output. The equal-timestamp case requires scoring the entire group to establish its ordering. These generated transcripts contain short messages and do not reproduce the byte size, tools or agent mix of a real history.

After the cold search exited, the background worker published complete generations for both agents. The generated source corpus and both private indexes were removed after verification.

## Reproducing the invocations

The synchronous reference binary retained with the fixture driver has SHA-256 `96c86bbf63403721cc3bb01501b7d591a780825f5ba481fca53a8c023ddbce94`. The timing logs do not identify the exact hash of each intermediate hybrid binary. The equal-timestamp and distinct-timestamp measurements span a candidate-selection change.

Each command used `--index-dir <fixture-index> --agent claude,devin --scope all` before the arguments below. The cold run used a separate empty directory and a pseudo-terminal with `TERM=dumb`. The fixture supplied `HOME`, `SESSION_TRACKER_PROJECTS_DIR` and `DEVIN_SESSIONS_DIR`.

| Scenario | Remaining arguments | Status and diagnostics retained |
| --- | --- | --- |
| Initial build | `--format json index` | Exit 0. Diagnostic list was not logged. |
| Three fresh writes | `--format json search final-fresh-message-NNN --sort recent`, NNN = 020 through 039 | Both programs exited 0 in all 20 trials. The driver checked complete data equality and the hybrid completeness flag. Diagnostic codes were not logged. |
| Empty index | `search cold-preview-unique` | Exit 0. The terminal check asserted the preview, ordered hit and final count. Diagnostic codes were not logged. |
| Frequent literal, distinct recent activity | `search "older conversation item" --max-results 5` | Exit 0. The first ordered ref was verified. Diagnostic codes were not logged. |
| Frequent literal, tied activity | `search "older conversation item" --max-results 5` | Exit 0. The stderr log recorded `search_coverage`. |

## Verification after the review fixes, 2026-12-01

Repeated on the same machine and generated corpus with hybrid release binary SHA-256 `a9acacd09170f2255b0902e9b75c2e0a00babd1a49d38f222524bf1d2ec14742` and the reference binary identified above. The initial reference build took 74.83 s. The timed searches on the large corpus exited 0 with `search_coverage`. Freshness-trial JSON reported `incomplete: false` for both binaries.

- Three new writes per trial, same invocation as above using `probe-fresh-message-NNN` for 000 through 019. All 20 first searches matched the synchronous reference exactly. Complete JSON took 0.404 s at the median, 0.991 s at p95 and 1.888 s at maximum.
- Frequent literal with distinct recent timestamps, same invocation and five-result limit. First ordered output took 0.394 s, 0.408 s and 0.394 s.
- Empty index, same invocation with `--no-preview-snippet`. Reference preview at 2.768 s, first ordered result at 6.039 s, complete at 6.045 s. The transcript snippet appeared in the ordered result only.
- Backpressure check on a separate generated Claude-only store. Index one transcript, create 1,200 more and run `--agent=claude --scope=all search fresh-WAL-sentinel --sort recent --max-results 1201` with stdout piped. Read the first line and pause the consumer for two seconds. The search was still running, the WAL stayed at zero bytes and the index still contained one entry. After draining stdout, the search exited 0, and all 1,201 entries were present within 0.83 s. This check logged the result count and WAL size. It did not retain diagnostic codes.

The final release build (SHA-256 `7d9684c8d4c364afbed22f35de5c0b8ef7891f525688b02a58bca13701ce6619`) repeated the 20 trials with `final-fresh-message-NNN` for 020 through 039. Every first search found all three sessions while the writer was locked. Both programs exited 0 with identical result data, `incomplete: false` and `search_coverage`. Complete JSON took 0.378 s at the median, 0.770 s at p95 and 1.226 s at maximum.
