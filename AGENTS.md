# AGENTS.md

This file is the canonical coding-agent guidance for Slimetrail.

## Project

Slimetrail uses [Slugline](https://github.com/nielsmadan/slugline) 0.10.1 from crates.io to read local sessions from
Antigravity CLI, Claude Code, Codex, Cursor, Devin, Droid, OpenCode and Pi. Slimetrail builds a
private incremental SQLite index and provides search, reads, session lists and timelines. The
[CLI JSON v1 protocol](docs/user/json.md) and exit codes are the external contract. The Rust API
can change between releases ([ADR 0002](docs/decisions/0002-rust-cli-with-versioned-json.md)).

## Commands

Use `just` for repository tasks, each under a deadline:

```sh
timeout 900 just check
timeout 900 just check-all
timeout 900 just coverage
timeout 900 just build
```

`just check` runs formatting, Clippy with `pedantic` and `nursery` denied, all Rust tests with
`--all-features`, the Python tooling tests under `scripts/`, and a secret scan. `just check-all`
adds cargo-deny, cargo-machete, actionlint and rustdoc; the pre-push hook runs it through `curtains
run`. Plain `cargo test` skips tests that need the `test-hooks` feature. `just setup` installs
pinned tools into `.cache/tools` and the Lefthook hooks; it does not install `slimetrail` globally.

Workflows name actions by tag, locked by `.github/workflows/actions.lock`; run
`gh actions-lock` (the `github/gh-actions-lock` extension) after adding or changing an action.

## Architecture

Start with [architecture](docs/architecture.md). Slugline owns discovery, format handling,
exclusion matching, private database snapshots and the shared session and entry types. Check a
reader against the version in `Cargo.lock`. The [native store references](docs/reference/overview.md)
record the supported formats and evidence.

Slimetrail owns CLI configuration and JSON output (`src/cli.rs`, `src/dto.rs`), index protection,
refresh and reuse (`src/index/`), search and activity summaries. `src/model.rs` re-exports
Slugline's types and builds the discovery context. `src/roots.rs` preserves Slimetrail's
`ANTIGRAVITY_DATA_DIR` override and resolves configured `[stores]` entries alongside defaults.

Preserve these invariants:

- Keep agent stores read-only. Slugline opens only private database snapshots through SQLite
  ([ADR 0005](docs/decisions/0005-never-open-agent-databases-through-sqlite.md)).
- Report loss of coverage with `incomplete` and exit 1, including on cache hits
  ([ADR 0004](docs/decisions/0004-never-silently-miss-a-session.md)).
- Pass the same roots and exclusions to each reader and its `Source::inventory` call. Use
  `Inventory.matches` for omission reporting and Slugline's `ExclusionMatcher` for index checks
  ([ADR 0008](docs/decisions/0008-scrub-excluded-sessions-by-rewriting-the-index.md)).
- Reuse a row read under another exclusion list only if that list is known and a read under the
  active one would store the same. When a reader lets a list change stored content in a new way,
  make it show in the dependencies or fingerprint, or handle it in `store::cache`. Recheck stored
  keys, dependencies and Antigravity parents before serving indexed data. Follow stored Antigravity
  parents and roots (`sessions` and `conversation_links`) within each namespace and store folder
  when checking or clearing indexed sessions. Pass new links through `scrub::storable` before saving
  them.
- Keep the index private (0700 directory, 0600 files) and disposable. Bump the index version
  when a reader, schema or folded-text change affects stored data, or when Slugline changes the
  version of its conversation links. If a new Antigravity reader changes only sessions stored as
  partial, raise `ANTIGRAVITY_READER_VERSION` in `src/index/store.rs` instead. Check this with every
  Slugline update.
- The library emits `RefreshEvent`s. The CLI reports progress on stderr and results on stdout.

## Conventions

- Tests use synthetic fixtures and never read real stores; never add a real transcript to the
  repository. Tests that set store roots override every related environment variable, such as
  `CODEX_HOME` with `CODEX_SESSIONS_DIR`.
- New behavior gets observable tests. Test formats in Slugline and their effects on indexing and
  CLI results here. Follow [add-harness](.claude/skills/add-harness/SKILL.md) to add an agent.
- New code normally needs no comments or docstrings.
- Update the README and `docs/user/` for public changes. Check `docs/reference/` for affected
  stores when updating Slugline and keep probe dates tied to the original observations.
- Name reference documents after the product, never `claude.md`: on macOS that file loads as a
  `CLAUDE.md`.

The [documentation map](docs/overview.md) links current guides, references and decisions. Release
details live in [docs/release.md](docs/release.md). Run a publishing release, or create or push a
tag, only when the user asks for it or you are a maintainer allowed to release. `just release`
adds each release's entry to the top of `CHANGELOG.md`; earlier entries are never rewritten. The
real-store benchmark (`scripts/benchmark.py --real`) reads the user's sessions; run it only when
asked.
