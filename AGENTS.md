# AGENTS.md

This file is the canonical coding-agent guidance for Slimetrail.

## Project

Slimetrail is a Rust CLI, `slimetrail`, that reads local coding-agent session stores (Antigravity CLI,
Claude Code, Codex, Cursor, Devin, Droid, OpenCode, Pi) without modifying them, normalizes them into a private
incremental SQLite index, and searches, reads, lists and summarizes them. Its external contract is the
[version-1 JSON protocol](docs/user/json.md) plus exit codes; the Rust library has no stability
promise ([ADR 0002](docs/decisions/0002-rust-cli-with-versioned-json.md)).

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

## Architecture

Start with [architecture](docs/architecture.md). Source readers live in `src/sources/`, the index in
`src/index/`, and the CLI in `src/cli.rs` and `src/cli/`. The [native store
references](docs/reference/overview.md) record what each agent's store looks like and how that was
established.

Preserve these invariants:

- Never write to an agent's store, and never open an agent's database through SQLite; use the
  private snapshots in `src/sources/sqlite.rs` ([ADR
  0005](docs/decisions/0005-never-open-agent-databases-through-sqlite.md)).
- Never return a silently incomplete exit-0 result: lost coverage sets `incomplete` and exit 1 ([ADR
  0004](docs/decisions/0004-never-silently-miss-a-session.md)).
- Never open a file on the exclusion list, and never read an excluded session's rows. Every reader
  asks `exclude::Guard` first and sets `Discovery::excluded` ([ADR
  0008](docs/decisions/0008-scrub-excluded-sessions-by-rewriting-the-index.md)).
- Keep the index private (0700 directory, 0600 files) and disposable. Parser, schema or folded-text
  changes that alter stored data need an index version bump.
- The library writes nothing to stderr; the CLI renders `RefreshEvent`s. Stdout carries only
  results.

## Conventions

- Tests use synthetic fixtures and never read real stores; never add a real transcript to the
  repository. Tests that set store roots override every related environment variable, such as
  `CODEX_HOME` with `CODEX_SESSIONS_DIR`.
- New behavior gets observable tests. A new reader needs a test per probed feature; follow the
  `add-harness` skill to add an agent.
- New code normally needs no comments or docstrings.
- Update the README and the linked guides under `docs/user/` when the CLI, JSON or config contract
  changes, and the matching `docs/reference/` file when a reader's handling of a store changes.
- Name reference documents after the product, never `claude.md`: on macOS that file loads as a
  `CLAUDE.md`.

The [documentation map](docs/overview.md) links current guides, references and decisions. Release
details live in [docs/release.md](docs/release.md). Never run `just release`, create or push a tag,
or publish a release unless the user explicitly requests it. `just release` adds each release's
entry to the top of `CHANGELOG.md`; earlier entries are never rewritten. The real-store benchmark
(`scripts/benchmark.py --real`) reads the user's sessions; run it only when asked.
