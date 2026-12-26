# CLI goldens

These JSON envelopes capture the output of the released readers on synthetic stores. Run
`timeout 900 cargo test --locked --test cli_goldens` to compare them with the current binary.
The test checks exit codes independently, sorts object keys, substitutes `/fixture/store` for the
temporary root and sets index timings to zero. Array order and other values come from the CLI.

`inventory.json` covers cold and warm indexing, sessions, search locations and timeline across all
eight agents. The per-session files cover full read, entries and the last two entries. `append.json`
captures a torn Claude record followed by a completed append. `broken.json` captures the partial
results and diagnostic from a corrupt OpenCode database. `excluded.json` shows the indexed Claude
session before applying the list and the results with the list applied.

The Claude wrapper records are searchable verbatim. Current output marks the standalone
`<command-name>` and `<local-command-stdout>` records as ordinary user messages, so timeline counts
both as prompts. The Cursor fixture supplies a reply without a usable timestamp. Timeline returns
its remaining results with `timeline_missing_timestamps` and exits 1.
