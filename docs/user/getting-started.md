# Getting started

- [Install a release binary](#install-a-release-binary)
- [Build from source](#build-from-source)
- [Choose agents](#choose-agents)
- [Where slimetrail finds sessions](#where-slimetrail-finds-sessions)

## Install a release binary

Each [release](https://github.com/nielsmadan/slimetrail/releases) carries
`slimetrail-macos-universal`, `slimetrail-linux-x86_64`, `slimetrail-linux-aarch64` and
`SHA256SUMS`, plus GitHub build provenance. Verify a download against `SHA256SUMS` before running
it. Linux binaries are built on Ubuntu 24.04 against GNU libc; compatibility with older
distributions is not established. Windows is not supported: the implementation relies on Unix file
permissions and locks.

```sh
curl -fsSLO https://github.com/nielsmadan/slimetrail/releases/latest/download/slimetrail-linux-x86_64
curl -fsSLO https://github.com/nielsmadan/slimetrail/releases/latest/download/SHA256SUMS
grep ' slimetrail-linux-x86_64$' SHA256SUMS | sha256sum -c
install -m 0755 slimetrail-linux-x86_64 ~/.local/bin/slimetrail
```

## Build from source

Building needs Rust 1.89 or newer (edition 2024), [just](https://github.com/casey/just) and
`timeout` (install coreutils if it is missing). SQLite is bundled.

```sh
timeout 900 just build
./target/release/slimetrail --help
timeout 900 just install
```

`just install` installs into Cargo's installation directory, normally `~/.cargo/bin`, and replaces
an existing binary even when the version is unchanged. Add that directory to `PATH`. For another
prefix, run `CARGO_INSTALL_ROOT=/path/to/prefix timeout 900 just install`; the binary goes in that
prefix's `bin`. `just uninstall` removes it, with the same `CARGO_INSTALL_ROOT` when you used one.

## Choose agents

Slimetrail reads Antigravity CLI, Claude Code, Codex, Cursor, Devin, Droid, OpenCode and Pi. `--agent` selects which
stores a command uses, as a comma-separated list or by repeating the flag:

```sh
slimetrail search 'flaky' --agent claude,codex
slimetrail search 'flaky' --agent antigravity --scope all
slimetrail search 'flaky' --agent current   # the agent named by AGENT_HARNESS
```

`--agent all` selects all eight stores. That is the default unless an explicit session reference
narrows the selection. `current` reads `AGENT_HARNESS` and accepts any of the eight names in any
case; an unknown value fails before anything is written to the index or config. Agent selection is
independent of `--scope`: `--agent all` does not widen the directories searched.

A selected store that is missing or unreadable makes the response incomplete (exit 1), and stderr
names its agent and source. A store you did not select never affects the result. If you have only
some of these agents installed, select those to avoid the diagnostics.

slimetrail 0.1.0 used one flag per agent (`--codex`, `--all`, `--current`). Those flags now fail
with a message naming the `--agent` replacement.

## Where slimetrail finds sessions

Each store root comes from the first of these that is set, left to right. Empty values are ignored,
and Cursor overrides are also trimmed. `~` means the `HOME` slimetrail started with; environment
values are used as paths, not expanded like shell strings.

| Store | Root precedence |
| --- | --- |
| Antigravity CLI | `ANTIGRAVITY_DATA_DIR` → `~/.gemini/antigravity-cli` |
| Claude projects | `SESSION_TRACKER_PROJECTS_DIR` → `CLAUDE_CONFIG_DIR/projects` → `~/.claude/projects` |
| Codex sessions | `CODEX_SESSIONS_DIR` → `CODEX_HOME/sessions` → `~/.codex/sessions` |
| Codex native archive | `CODEX_HOME/archived_sessions` → `~/.codex/archived_sessions` |
| Codex title index | `session_index.jsonl` beside `CODEX_SESSIONS_DIR` when set; otherwise `CODEX_HOME/session_index.jsonl` → `~/.codex/session_index.jsonl` |
| Cursor transcripts | `CURSOR_DATA_DIR/projects` → `~/.cursor/projects` |
| Cursor chats | `CURSOR_CONFIG_DIR/chats` → `XDG_CONFIG_HOME/cursor/chats` → `~/.cursor/chats` |
| Devin database | `DEVIN_SESSIONS_DIR/cli/sessions.db` → `XDG_DATA_HOME/devin/cli/sessions.db` → `~/.local/share/devin/cli/sessions.db` |
| Droid | `(FACTORY_HOME_OVERRIDE or HOME)/.factory/sessions` |
| OpenCode 2.x database | `OPENCODE_DB` (relative to the OpenCode data directory if not absolute) → `XDG_DATA_HOME/opencode/opencode.db` → `~/.local/share/opencode/opencode.db` |
| OpenCode legacy detection | `(XDG_DATA_HOME or ~/.local/share)/opencode/storage` |
| Pi | `PI_SESSIONS_DIR` → `PI_CODING_AGENT_SESSION_DIR` → `PI_CODING_AGENT_DIR/sessions` → `~/.pi/agent/sessions` |
| Ringleader archive (optional) | `(XDG_DATA_HOME or ~/.local/share)/ringleader/archive` |

Antigravity CLI (`agy`) stores its active conversations in SQLite and exports JSONL transcripts.
Slimetrail combines them to recover forked history and account for rewinds. Older opaque `.pb`
conversations can be read from their available exports. Missing or unverifiable transcript coverage
returns exit 1. `ANTIGRAVITY_DATA_DIR` is a Slimetrail root override for the CLI store.
See [Antigravity CLI](../reference/antigravity-cli.md) for the formats and coverage boundaries.

The [ringleader](https://github.com/nielsmadan/ringleader) archive can hold transcripts from several
agents in one folder. Slimetrail reads each recognized Claude, Codex, Cursor, Droid or Pi transcript
there as an archived session of its own agent. The archive may be absent without making a result
incomplete.

What slimetrail reads from each store, and what it leaves out, is in the [native session
stores](../reference/overview.md) reference.
