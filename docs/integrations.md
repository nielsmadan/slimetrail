# Consumers and migration boundaries

[Slugline](https://github.com/nielsmadan/slugline) discovers and reads native stores and supplies
normalized sessions and entries. Slimetrail indexes them and provides search, reads, lists and
timelines. External consumers use the [CLI JSON v1 protocol](user/json.md). Consumer migrations
are deferred beyond v1 and should proceed one consumer at a time.

## Consumer map

This map records the integration landscape identified during the 2026-11-16 design. Paths are
relative to the named repositories. Recheck each consumer before migrating it.

| Consumer | Reference location | Responsibility |
| --- | --- | --- |
| ringleader scan / registry | ringleader: `ringleader/sources/` | Session metadata: cwd, title, freshness and git information |
| `rl analyze` | ringleader: `ringleader/analysis/claude.py`, `codex.py` | Detailed requests, tool calls, rewinds and compactions for Claude and Codex |
| `rl usage` | ringleader: `ringleader/usage/` | Tokens and cost for five agents, excluding Cursor at design time |
| check-agent-logs | loadout: `skills/check-agent-logs/scripts/search_agent_logs.py` | Classified entries, search, read and timeline |
| time-reconstruct | loadout: `skills/time-reconstruct/scripts/reconstruct.py` | Session spans, obtained by importing the check-agent-logs script |
| circus | ringleader's `rl --json` interface | Indirect session consumption through ringleader |

An app that only needs recent context, such as the last turns of the session that made a request,
can bundle the slimetrail binary and call `slimetrail tail <ref> --format json`. That command never
creates the index; see [read the last entries](user/sessions.md#read-the-last-entries). The caller
still has to establish which session to read: a ref guessed from a working directory can name the
wrong conversation.

Ringleader retains its registry, classification, token/cost accounting and all native-store
mutations: rename, hide, archive, delete, companion-file moves, workspace relocation/rebinding,
launch and fork. Slimetrail does not implement those capability protocols. GitHub binary releases
follow the [release workflow](release.md). Consumer distribution work, including Homebrew changes,
remains separate.

## Reference implementations

These upstream sources informed the design and provide references for compatibility comparisons.

- The read half of Ringleader's `Source` (`discover`, `parse`, `RawRef`, `NormalizedSession`) is in
  `ringleader/sources/base.py`. Readers used for comparison include `claude_code.py`, `codex.py`,
  `cursor.py`, `droid.py` and `pi.py`, with helpers in `slug.py` and `transcript.py`.
- Loadout's `skills/check-agent-logs/scripts/search_agent_logs.py` provides `Entry`, `SessionMeta`,
  `read_jsonl_session`, search, rendering and activity spans. Its `test_search_agent_logs.py` and
  ringleader's `ringleader/devtools/` provide synthetic-fixture precedents.
- Ringleader's `ringleader/analysis/store.py`, `build.py`, `ingest.py` and `docs/tech/analysis.md`:
  versioned, disposable index files, fingerprint invalidation, locking and safe old-version pruning.
- Ringleader's `docs/reference/agent-session-management.md` and
  `docs/reference/coding-agent-session-search.md`: the original format and search research.

The [user guides](user/overview.md), [architecture](architecture.md) and [native store references](reference/overview.md)
describe current behavior. Slugline opens only [private database snapshots](architecture.md#private-sqlite-snapshots)
through SQLite.

## Migration checks

Invoke the binary with an argument array and consume the JSON envelope and exit status together.
Exit 1 means partial source coverage and may still contain useful results; it must not become a
complete empty result in a wrapper. Pin the consumer's expected protocol version independently of
the private index schema. Pass `-i` to keep the reference script's always case-insensitive search;
slimetrail defaults to smart case.

JSON v1 includes `opencode` as an agent value. Consumers should tolerate additions to the agent
list without a protocol version change. OpenCode is selected by default; a missing default store
counts as empty and complete, so callers on machines without it no longer need `--agent` to avoid
`source_unavailable` and exit 1. Use `--agent opencode`, `--agent current` with
`AGENT_HARNESS=opencode`, or an `opencode:…` ref to narrow to OpenCode. The pre-0.2.0 `--opencode`
flag is still invalid. Argument parsing errors write to stderr before JSON output is available.

The v10 index stores Slugline's entry origins. JSON v1 exposes `automated` and the normalized
`role`, `kind` and `subtype`. A record containing a reminder and a question can now yield two
entries. Recompute saved entry positions, offsets and prompt counts after upgrading. Compare
[synthetic CLI results](../tests/fixtures/cli-goldens/README.md) when checking an integration.

Use the envelope’s `incomplete` field and the process exit status to decide whether the result
covers the selected sources. For synchronous index queries, `index_required` identifies agents over
the build limit, and `refresh_in_progress` means the command answered from the published state. An
explicit `slimetrail index` can satisfy the build requirement. When `coverage_rebuild_pending` is
present, search can still return a complete result by scanning the sources. Run `slimetrail index`
to finish an interrupted coverage rebuild. Pass `--format json` for scripted use.

An unreadable or malformed Codex title index adds a shared `source_unavailable` or
`malformed_metadata` diagnostic. `search_coverage`, `coverage_excluded`, `coverage_mismatch`,
`siblings_scope`, `sessions_excluded` and `index_clearing` are informational. An empty search in
siblings scope can report both `siblings_scope` and `coverage_rebuild_pending` after a successful
source scan. Use `--scope all` when the conversation may have started elsewhere.

Search coverage defaults to `compact` when the config does not set it, so a consumer migrating from
a reader that searched all text can get fewer matches: reasoning is not searched and only the last 2
KB of each tool result is. Such searches carry `search_coverage`. A consumer that needs everything
should have the user set `coverage = "full"` (or run `slimetrail index --coverage full`); once the
config sets coverage, `search_coverage` is no longer reported, and `coverage_mismatch` reports an
index still built at the other coverage until `slimetrail index` rebuilds it.

Use the [differences from the reference
script](reference/check-agent-logs.md#differences-from-the-reference-script) when comparing old and
new readers. Preserve synthetic expected-output fixtures while both implementations coexist; never
add real transcripts to the repository. The generators at `tests/fixtures/jsonl/generate.py` and
`tests/fixtures/query/generate.py` take the reference `search_agent_logs.py` path as their first
argument. Regeneration requires reviewing intentional differences, rather than treating the
reference output as authoritative for every field.

Before replacing a consumer's reader, establish that its required metadata or analysis facts are
represented by the public protocol. Normalized search entries do not by themselves promise parity
with ringleader's detailed analysis or usage readers.
