# Changelog

All notable user-facing changes to Slimetrail. While the project is on `0.x`, breaking changes may
land in a minor release and are called out explicitly.

`curtains` writes each release's section from its commit messages when the release is cut.
Don't edit this file by hand or add an `Unreleased` section; `curtains` refuses to release while
one is present.

## 0.9.0 - 2027-01-02

### Features

- Share exclusion matching across search passes (#45)

### Fixes

- Detect hidden Antigravity descendants in forget --check (#44)
- Align canonical and lexical store roots for exclusion caching (#46)
- Recover cyclic Antigravity sessions under exclusions with Slugline 0.10.1 (#47)
- Target single-key rediscovery on drifted sessions (#48)
- Speed up Antigravity searches with Slugline 0.10.2 (#49)

## 0.8.0 - 2027-01-01

### Features

- Searches with an exclusion list reuse stored Antigravity links (#38)
- Searches answer while a deleted session is cleared from the index (#40)
- Partly read Antigravity sessions are read again when the reader improves (#41)

### Fixes

- Clean deleted sessions in place when the exclusion list has paths (#31)
- Search large session databases faster on macOS with an exclusion list and say why an Antigravity session is partial (#32)
- Keep the progress of clearing excluded sessions when a command is stopped (#34)
- A shorter exclusion list no longer makes every session be read again (#39)

## 0.7.0 - 2026-12-29

### Features

- Add read-only forget --check for exclusion status (#26)

### Fixes

- Treat missing default agent stores as empty (#24)
- Wait up to a minute for a busy index before failing (#25)
- Deleting a session that is not excluded no longer rewrites the whole index (#27)
- Retry transient source failures on live session reads (#28)
- Adding to the exclusion list no longer makes every session be read again (#29)
- Read Antigravity sessions while they are written and ignore case in excluded IDs (#30)

## 0.6.0 - 2026-12-28

### Features

- Read agent sessions through Slugline
- Support additional session folders in config

## 0.5.0 - 2026-12-26

### Features

- Keep listed sessions out of slimetrail and forget them from the index (#17)

## 0.4.0 - 2026-12-23

### Features

- Read a session's last entries without the index
- Add Antigravity CLI session support

## 0.3.1 - 2026-12-10

No user-facing changes.

## 0.3.0 - 2026-12-09

### Features

- Add session filters and time-based search sorts
- Bring back opencode support
- Pinpoint search matches in transcripts
- Search for multiple patterns
- Filter search by session patterns
- Report uncapped search totals
- Control search snippet highlighting

### Fixes

- Treat an index file that is mid-unlink as absent (#10)

## [0.2.0] - 2026-12-01

### Features

- Read compressed Codex rollouts
- Let concurrent searches read while another process refreshes
- Reparse only changed Devin sessions and verify content in slimetrail index
- Parse only the appended tail of growing transcripts
- Add compact search coverage with a config file
- Estimate index builds and gate large ones behind slimetrail index
- Add smart-case, whole-word and refs-only search flags
- Highlight search matches
- Replace agent flags with --agent and hint at wider scope
- Stream search results newest-first

### Bug Fixes

- Treat Codex sessions with the vscode source as interactive
- Keep refreshes stable while agent stores are being written
- Resolve review findings in index refresh, readers and api
- Make fresh sessions searchable immediately

## [0.1.0] - 2026-11-21

### Features

- Add indexed agent session search
- Add devin session support
- Read Codex, Pi and Droid sessions from the ringleader archive
- Read Cursor sessions from the ringleader archive

### Bug Fixes

- Align justfile commands
- Render readable search results
- Upgrade rusqlite to patch sqlite cve

[0.2.0]: https://github.com/nielsmadan/slimetrail/compare/v0.1.0..v0.2.0
[0.1.0]: https://github.com/nielsmadan/slimetrail/tree/v0.1.0

