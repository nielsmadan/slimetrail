---
name: add-harness
description: Add a coding-agent store to Slimetrail. Check Slugline support, survey the format without exposing transcript text, probe missing features, then integrate the reader with indexing, search, tests and docs. Use for "add harness", "support another agent" or "slimetrail should read X sessions".
---

# Add a harness to slimetrail

[Slugline](https://github.com/nielsmadan/slugline) owns native readers and the normalized model.
Slimetrail uses Slugline 0.10.0 from crates.io and owns indexing, search and the CLI. Check the
version in [Cargo.lock](../../../Cargo.lock) for an existing Rust reader. Use its evidence to fill the
[probe matrix](references/probes.md), and probe gaps. Record each feature or cite the source
showing it is unsupported. If the reader is missing, implement it in Slugline first.

Keep the research notes in the Slimetrail checkout.

```bash
SURVEY=.claude/skills/add-harness/scripts/survey.py
NOTES=.local/harness-research/AGENT     # AGENT = the new agent id; .local/ is gitignored
mkdir -m 700 -p "$NOTES"
```

## Privacy rules (apply throughout)

- Agent stores are read-only. Never modify, move or delete native files, even probe sessions; tell the user what probe sessions exist and let them decide.
- Never open a native SQLite database through SQLite, even read-only — it can create sidecars. `survey.py` copies the DB and WAL into a private temp directory first; do the same for any ad-hoc query.
- Keep transcript text out of the conversation. Use `survey.py` for structure and counts. Use
  `--marker` to find records and a separate `--record FILE:LINE` to inspect them privately.
- Notes, survey output and any copies stay under `.local/`. Fixtures are synthetic: mirror the observed structure with invented text. Never commit or paste a real record.

## Instructions

### Step 1: Pin down the harness

Ask the user (in one message) for anything not already given:
- Harness name and CLI binary.
- The agent id: one lowercase word used for `--agent AGENT`, `AGENT_HARNESS` and the `AGENT:ID` ref prefix. Suggest one.
- Whether it is installed and has an existing session history.

Record the answers and `CLI --version` in `$NOTES/notes.md`.

### Step 2: Research docs and source

1. Check the [native store references](../../../docs/reference/overview.md) and Slugline's
   [Rust reader guide](https://github.com/nielsmadan/slugline/blob/main/rust/README.md).
   For other precedents, see [the integration references](../../../docs/integrations.md#reference-implementations).
2. Load `research-tech` for the docs search. Look for: session storage location and every env var that overrides it, file format (JSONL, JSON, SQLite, other), headless/non-interactive mode, resume/continue, fork/branch, compaction, subagents/tasks, session naming, archive/delete.
3. Search GitHub for other tools that already parse this harness's sessions (session viewers, checkpointing tools, trajectory converters): `gh search code "HARNESS" transcripts`, `gh search issues "HARNESS session" transcript`. Their parsers, tests and bug trackers often document the schema, write timing and storage quirks more precisely than official docs. Treat their env-var conventions as theirs until confirmed.
4. If the harness is open source, read the source — it is authoritative over docs. Use `gh` (`gh repo view`, then `gh api --method GET repos/OWNER/REPO/contents/PATH -H "Accept: application/vnd.github.raw"`). Find the session writer, the record type definitions (TS types, Rust structs, Pydantic models), the store-path resolution including env overrides, and how subagent/fork/compaction write their records.
5. Write a "Docs/source" section in the notes: store root precedence (in the table form of `docs/user/getting-started.md`), format, record types claimed, feature support, with links or file paths for each claim.

Success: notes name a store root, its overrides, the format and which probe features exist.

### Step 3: Survey existing local logs

Look for the store at the documented root and the usual candidates: `~/.NAME`, `~/.config/NAME`, `~/.local/share/NAME`, `~/Library/Application Support/NAME`, and any env override that is set. Then:

```bash
timeout 300 python3 -I "$SURVEY" STORE_ROOT --max-files 200 > "$NOTES/survey.txt"
```

For a store holding one JSON document per session with an array of steps/messages, add `--split KEY` (e.g. `--split steps`) so each element is surveyed as a record. For SQLite, the script surveys a private copy; JSON in text columns gets the same skeleton.

If the store is unreadable from this session (EPERM, sandbox denial), don't stop and don't request a grant first: write `$NOTES/observe.sh` that runs `CLI --version`, `CLI --help`, lists the store tree (names, sizes, mtimes; skip credential and log contents) and runs the survey into `$NOTES/`, dry-run it against a synthetic store under the scratchpad (via the root's env override), and ask the user to run it in their own terminal. Survey output is redacted, so reading it back is safe.

Read `survey.txt`: layout patterns (where sessions and child sessions live), record discriminators and counts, key paths per record kind, enum values (roles, content block types). Compare against the docs/source claims and note every mismatch — the observed shape wins.

If the harness is not installed, or the store is empty or tiny (fewer than ~5 real sessions), go to Step 4. Otherwise continue to Step 5 and use Step 4 only if real usage is missing a feature.

### Step 4: Have the user install it and run real sessions

Ask the user to install the harness, log in, and do some ordinary work with it — a few sessions in a real project, ideally including: a multi-turn conversation with tool use, a subagent/task delegation, resuming a session, renaming one, and a compaction. Real usage reveals records synthetic probes miss (images, long tool output, errors, hooks, MCP calls). Wait for the user to confirm, then rerun Step 3.

### Step 5: Run probe sessions

Follow `references/probes.md`: generate markers, create probe directories, and run one probe per feature (basic, tool, reasoning, resume, subagent, fork, compact, title, cwd, abort, injected content), headless where possible and through tmux for interactive-only features. After each probe, locate its records with `--marker` and record the structure in the notes.

Before the first probe:
- **Sandbox:** if this session runs inside a sandbox, the harness probably cannot write its store under `$HOME`. Check with `nono why --self --path STORE_ROOT --op write`. If denied, write the probe commands to `$NOTES/probes.sh` and ask the user to run it **in their own terminal** (not a `!` command, which inherits this sandbox), then continue with the survey steps once they confirm.
- **Permissions:** run probes in the harness's read-only auto-approval mode, never a bypass-all mode (see `references/probes.md`).
- **Cost:** probes use the user's harness account. Tell the user how many sessions you will run (typically 10–12, each a few turns) and use the cheapest model that supports the feature.

Success: every row of the probe matrix has a finding or a cited "unsupported".

### Step 6: Write the mapping

Write a mapping to Slugline's model covering the following.

- **Canonical store.** Identify the source of live and archived history and how to reconcile
  exports, native records and revisions.
- **Identity.** Record the native ID source, duplicate resolution and stable entry IDs.
- **Session metadata.** Record cwd, title precedence, derived title, branch, freshness and parent.
- **Entries.** Map each record to its role, `Kind`, `EntryOrigin`, subtype, `automated` and
  `Searchable`. Include reasoning, compaction, mixed tool calls and outputs, and ignored kinds.
- **Automation.** Identify child, hook, injected and peer content. Check how a reminder and
  a question in the same record affect titles, `--human-only` and timeline counts.
- **Tree-shaped stores.** Trace the live branch and the treatment of compacted, retried and
  reverted turns.
- **Children and forks.** Record which have separate sessions and how copies affect search counts.
- **Fingerprints.** Include companions, title indexes and database sidecars.
- **Coverage.** Identify unsupported formats and record types that require diagnostics.

Show the user this mapping and get agreement before coding. Decisions about forks, compaction and automation change search results and timeline totals.

### Step 7: Integrate the reader

#### In Slugline

Use a reader with similar storage as a guide. Check these requirements against the published source
or implement them in Slugline's Rust crate.

- Add the agent to `Agent` and `Agent::ALL`, provide its string name and ref parsing, and resolve
  its store paths in `Roots` and `resolve_roots`. Register the reader for both ordinary and staged
  discovery.
- Implement `Source::inventory` for full discovery and targeted lookup. Honor the supplied
  `DiscoveryContext`, including indexing mode and exclusions. Check paths and companions before
  opening them, including possible companions before probing a shared archive. Filter excluded
  payloads in shared databases. Return `Inventory.matches` separately from coverage diagnostics.
- Return a `RawSession` with its key, source, dependencies and fingerprint. Use private SQLite
  snapshots under the caller's staging directory. For shared stores, supply the change key and
  content hashes that `DiscoveryLookup` needs for reuse and verification.
- Have `Source::parse` emit contiguous entries with consistent keys and return `ParsedSession`
  with diagnostics and completeness. Set `recheck` for results that can change without a new
  fingerprint, such as a final line still being written.
- For live files, expose the transcript and detect drift. For appendable JSONL, support
  `AppendObserver` and `AppendState` through the last complete newline. Reject a resume if
  identity, companions, the checked prefix or a late header invalidate the saved state.
- Test each observed format and the exclusion, recovery and missing-store cases with invented
  data. Use the published Slugline version containing the reader for the integration.

#### In Slimetrail

Update the Slugline version in both dependency entries in `Cargo.toml` and refresh `Cargo.lock`.
Use the shared model and registry. The CLI derives its agent names from `Agent::ALL`.

```bash
rg 'Agent::Pi|Agent::ALL|source_roots|reader_roots' src tests
rg -iw 'pi|eight' README.md AGENTS.md docs/user docs/reference scripts tests
```

- **Roots and stores.** Extend `Context::reader_roots` and `ProtectedRoots::source_roots` in
  `src/model.rs`. Choose directory, parent or file and sidecar protection. Test overlapping
  destinations and environment precedence. Extend `Stores` in `src/config.rs` and add the agent to
  `src/roots.rs` (`AgentRoots`, `agent_uses_archive`, `resolve_store_dir`, `resolve_agent_with_archives`,
  `default_store_dirs`, `overflow_roots`, `roots_own_live`, `copy_agent_fields`, `agent_roots_covered_by`).
- **Index.** Add database-backed readers to the scratch staging check in `src/index/tail.rs` and
  check `has_db_backed_identity` in `src/index/scrub.rs`. Set compact and full calibration defaults
  in `src/index/estimate.rs` from measurements or a comparable agent. If listing a parent hides
  children, check how `src/index/scrub.rs` and indexed reads apply that rule to stored sessions.
  Check what an exclusion list changes in a session that stays visible, and add it to the table in
  [Reuse under another list](../../../docs/architecture.md#reuse-under-another-list). An effect that
  shows in neither dependencies nor fingerprint needs its own rule in `store::cache`.
- **Timeline.** Check child inclusion in `src/timeline.rs` against the mapping.
- **Version.** Bump `VERSION` and `DATABASE` in `src/index/schema.rs` when a new root changes the
  namespace or reader changes affect stored data. For a reader that only improves partial Antigravity
  sessions, raise `ANTIGRAVITY_READER_VERSION` in `src/index/store.rs` instead. Test pruning and [index upgrades](../../../docs/user/index.md#upgrades-and-disk-space).
- **Tests.** Extend agent lists, root assertions and `tests/exclusions.rs`. Use synthetic stores
  to check search, reads, tail, timeline, reuse and partial results. Review [CLI goldens](../../../tests/fixtures/cli-goldens/README.md)
  against the mapping. Preserve JSON v1.
- **Benchmark.** Extend `AGENTS`, `roots()` and `synthetic()` in `scripts/benchmark.py` and add a
  case in `scripts/test_benchmark_generator.py` for the new format.
- **Docs.** Update the agent lists in `README.md`, `AGENTS.md`, `docs/user/getting-started.md`
  and `docs/user/json.md`. Add the store roots and a reference with format markers, coverage,
  timeline rules and dated probe evidence. Update `docs/reference/overview.md` and any affected
  guides.

### Step 8: Verify

1. Run `timeout 900 just check` and read the full result.
2. Smoke-test the new agent with synthetic data or an authorized probe store and a fresh
   private index. Keep output under `$NOTES`.
   ```bash
   timeout 900 just build
   INDEX=$(mktemp -d "$NOTES/index.XXXXXXXX")
   timeout 900 ./target/release/slimetrail index --agent AGENT --index-dir "$INDEX" --format json > "$NOTES/smoke-index.json"
   timeout 900 ./target/release/slimetrail sessions --agent AGENT --scope all --index-dir "$INDEX" --format json > "$NOTES/smoke-sessions.json"
   timeout 900 ./target/release/slimetrail search SLIMEPROBE --agent AGENT --scope all --index-dir "$INDEX" > "$NOTES/smoke-search.txt"
   ```
   Start with `index` because `sessions` in JSON mode has a 20 s build limit. Check each exit
   code and diagnostic. Verify marker locations, automation in `entries`, the transcript in
   `read AGENT:ID --mode log` and timeline spans over the probe window.
3. Exercise an all-agent cold build with synthetic stores. Check that unchanged sessions are
   reused and that a changed exclusion list forces a fresh read of affected sources.
4. Remove the throwaway index. Leave `$NOTES` for the user and list any probe sessions created.

## Examples

### Example: a harness with almost no local history

User says: "add support for gemini cli to slimetrail"

Actions:
1. Agree on id `gemini`; record the CLI version.
2. Research the docs and the open-source repo: store root and its env override, record format, headless flag, compaction and saved-chat commands — each with a source link in the notes.
3. Survey finds 3 sessions, too few. Ask the user to run a handful of real sessions, then resurvey.
4. Probe headless for basic/tool/resume/subagent/cwd, and through tmux for compaction, saving/forking a chat and abort. Suppose the subagent probe's child marker shows up inline in the parent file: record "no separate child session; child content marked by its tool record".
5. Present the mapping (e.g. compaction summary → automated meta; saved chats → separate sessions) and get agreement.
6. Add the reader and probe cases in Slugline. Use the published version in Slimetrail and check indexing.
7. `just check` passes; the smoke search finds every probe marker in the expected session.

Result: `slimetrail search X --agent gemini` works, and `docs/reference/gemini.md` documents its boundaries.

### Example: harness already in heavy use

User says: "slimetrail should read Amp sessions too, I've been using it for weeks"

Actions: skip Step 4; the survey covers real usage. Probes run only for features the survey didn't show (fork, compaction, abort).

## Troubleshooting

### The store directory returns EPERM or "Operation not permitted"
**Cause:** This session's sandbox has no grant for the harness's store, so even existence can't be checked.
**Solution:** Confirm with `nono why --self --path STORE_ROOT --op read`. Route the survey and the probes through scripts the user runs in their own terminal (Step 3), and mention the denial to the user; whether to add a grant is their call.

### Probe sessions don't appear in the store
**Cause:** The harness ran inside this session's sandbox and could not write its store, or an env override points elsewhere, or headless mode doesn't persist sessions.
Check the harness output for write errors and the documented root overrides. Check whether
headless mode needs an explicit flag to save sessions. If the sandbox denied writes, have the user
run `probes.sh` in their own terminal.

### `survey.py` reports "(no discriminator)" for most records
**Cause:** The store uses a discriminator key the script doesn't check.
**Solution:** Use `--record FILE:LINE` on a few lines to find the real discriminator, then add the key to `DISCRIMINATORS` in the script.

### A marker is found in several sessions
**Cause:** Resume, fork or a subagent copied history, or the parent records the child's prompt.
**Solution:** That is the finding. Record which copy is canonical and decide in the mapping whether copies are indexed.

### Smoke run exits 1
**Cause:** A selected store is incomplete — unparseable records, an unsupported legacy format, or churn while the harness was running.
Read the stderr diagnostics and retry after writes settle. Fix reader gaps in Slugline and
document unsupported formats in the store reference.
