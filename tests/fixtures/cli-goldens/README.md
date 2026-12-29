# CLI goldens

These JSON envelopes capture the output of the Slugline readers on synthetic stores. Run
`timeout 900 cargo test --locked --test cli_goldens` to compare them with the current binary.
The test checks exit codes independently, sorts object keys, substitutes `/fixture/store` for the
temporary root and sets index timings to zero. Array order and other values come from the CLI.

`inventory.json` covers cold and warm indexing, sessions, search locations and timeline across all
eight agents. The per-session files cover full read, entries and the last two entries. `append.json`
captures a torn Claude record followed by a completed append. `broken.json` captures the partial
results and diagnostic from a corrupt OpenCode database. `excluded.json` shows the indexed Claude
session before applying the list and the results with the list applied.

Slugline separates the Claude reminder from the question that follows it. The two entries
share a timestamp and have distinct source IDs. The canonical transcript now has eight entries,
so the completed append starts at index 8. The slash command reads `/example needle args`.
The reminder and local command output are searchable automated metadata. The shorter text
changes read lengths, and the new kinds change search snippets and scores in the archive,
broken-store and inventory cases. The canonical timeline counts three prompts.

The Cursor fixture supplies a reply without a usable timestamp. Timeline returns
its remaining results with `timeline_missing_timestamps` and exits 1.

The database snapshots include a native Antigravity conversation from `conversations/agy-native.db`.
Its fixture SQL inserts two timestamped protobuf steps, a user prompt and an assistant reply.
Devin and OpenCode child sessions are searchable with their parent refs and automated entries.
The database exclusion list names both child refs. The parents remain visible and searchable.
The archive case returns a standalone archived transcript and the live version of a duplicated ref.

When entries are only added to the exclusion list, unaffected fresh rows stay reusable. In
`excluded.json`, the two remaining Claude transcripts are reused. In `database-excluded.json`, the
OpenCode parent is reused while the Devin parent is reparsed because its excluded subagent changes
its restricted node fingerprint.

In `wrapper-first.json`, Claude's standalone reminder and Codex's environment context are
searchable automated metadata. Each session derives its title from the question and counts
one prompt. Search gives the metadata a lower weight than a message.
