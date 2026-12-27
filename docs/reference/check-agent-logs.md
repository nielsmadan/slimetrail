# check-agent-logs reference reader

Loadout's `skills/check-agent-logs/scripts/search_agent_logs.py` supplied the original Python
reference for synthetic JSONL and query fixtures. The generators
[`jsonl/generate.py`](../../tests/fixtures/jsonl/generate.py) and
[`query/generate.py`](../../tests/fixtures/query/generate.py) take the script's path as their
first argument. Review differences against Slugline and the [CLI goldens](../../tests/fixtures/cli-goldens/README.md)
before updating expected values.

## Differences from the reference script

These differences affect callers moving to Slimetrail.

1. Default search is a literal substring; the script's regex behavior needs `--regex`. Rust regex
   syntax and simple case folding can differ from Python's, and zero-width matches are ignored. The
   script always matches case-insensitively; smart case makes a query with an uppercase letter (for
   `--regex`, an uppercase literal) case-sensitive unless `-i` is given.
2. The public output is a versioned CLI JSON envelope with explicit types. Consumers call the
   binary; importing a module is not the integration model.
3. Every selected-source failure returns incomplete coverage with exit 1, even when no usable source
   remains, and fatal usage, index or runtime failures return 2. This replaces the script's
   differing all-agent and explicit-selector failure exits.
4. Non-string Codex tool arguments and results render as deterministic insertion-order JSON, not
   Python `repr`; string payloads stay strings.
5. Slimetrail routes recognized Antigravity, Claude, Codex, Cursor, Droid and Pi transcripts in
   the mixed ringleader archive to their own readers. It also reads native Codex archives.
6. Cursor legacy text transcripts produce incomplete coverage with an `unsupported_transcript`
   diagnostic. Cursor tool output comes from the supported JSONL records.
7. Native `thinking` and `reasoning` blocks become metadata with subtype `reasoning`. Content arrays
   keep adjacent message, reasoning and tool runs in source order instead of flattening reasoning
   into messages and collecting tools separately. This changes emitted-item ordinals for mixed
   blocks; lite reads exclude reasoning, and with full coverage meta-only searches score it at
   weight 2.
8. Search coverage defaults to `compact`, which the script does not have: reasoning is not searched
   and only the last 2 KB of each tool result is, so a default search can miss matches the script
   finds. `coverage = "full"` searches all text except duplicated Claude `toolUseResult` values.
9. Use `--agent NAME[,NAME…]` for agent selection. Repeat the flag or choose `all` or `current`.
   The script used separate flags such as `--claude`, `--pi`, `--all` and `--current`.
10. Slugline splits reminders, commands and output from user text. It treats Codex environment
    context and skills as automated metadata. Entry locations, scores, derived titles and prompt
    counts can change.
