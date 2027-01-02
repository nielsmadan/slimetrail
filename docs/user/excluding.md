# Keep sessions out

- [Write the list](#write-the-list)
- [Use the list](#use-the-list)
- [What a list matches](#what-a-list-matches)
- [Remove text that is already indexed](#remove-text-that-is-already-indexed)
- [Limits](#limits)

Use an exclusion list to keep sensitive sessions out of searches, reads and the index. To keep
a transcript closed, list its file path as well as its session ref. Slimetrail also clears stored
copies from the index in use.

## Write the list

The list is a JSON file. All three keys are required, and no others are allowed:

```json
{
  "version": 1,
  "sessions": ["claude:SESSION_ID", "codex:SESSION_ID"],
  "paths": ["/absolute/path/to/a/file-or-folder"]
}
```

`sessions` holds full refs (`agent:id`), as printed by `search -l` and `sessions`. An ID has only
ASCII letters, digits, `-` and `_`. A Devin subagent's has one `/` as well (`devin:ID/AGENT`). List a
session whose ID has any other character by its path. `paths` holds
absolute paths of files or folders. A trailing slash makes no difference, and a path that does not
exist is allowed.

**List both the ID and the path of a session.** With its path alone, archived copies, its subagents'
files and old Claude `agent-*.jsonl` files can still show. With its ID alone, a
renamed transcript can require a header read every time it changes. List the path to keep it closed.

A missing list, invalid JSON, an unknown key, version or agent, an invalid ID or a relative path
stops the run with exit 2 before store access or index writes. The error names the list and
identifies the problem. A malformed JSON object can give a line and column.

## Use the list

Pass it to any command:

```sh
slimetrail search 'connection refused' --scope all --exclude-file held.json
```

Or set it in [`config.toml`](index.md#choose-search-coverage), as an absolute path:

```toml
exclude_file = "/home/me/held.json"
```

When both are set, both lists apply. Prefer the config key for a list you always want to use. The
list applies to every folder configured under [`[stores]`](index.md#additional-session-folders) as
well as the stores resolved from `HOME` and the environment. A run without the list can index the
listed sessions again. When the list changes, slimetrail reads only the sessions that come back and
those whose stored text, title, project folder or parent the changed entries could affect. Commands
with different lists can take turns on one index. If one list names a session that the other leaves
visible, one command indexes it each time and the other [clears
it](#remove-text-that-is-already-indexed) again, which can take minutes on a large index.

`search`, `sessions`, `timeline` and `index` report omitted sessions or files with an informational
[`sessions_excluded`](json.md#informational-diagnostics) note. A ref named in the list gives
exit 2 for `read`, `entries` and `tail`. A path can also hide the session during discovery.

**Check unmatched entries.** The note names list items that matched nothing in the stores
examined. Check the ID, the exact path and whether the session still exists. `read` and
`entries` also report unmatched entries. `tail` looks up one session.

- With `--agent claude`, the report covers Claude refs and paths in the stores it checked.
- The report skips stores that could not be read, including an agent whose `[stores]` folder or
  configured archive is missing.
- A skipped folder can hold a listed ID. The note says which refs matched nothing outside
  skipped folders.

## What a list matches

- **Session refs.** The ID matches literally, ignoring ASCII case, anywhere in a file or folder
  name below any store directory or archive. This includes archived copies and Claude subagent
  folders. The agent prefix scopes exact session and database matches. Listing an Antigravity
  parent covers its descendants. Listing a Devin parent covers its children. Listing one Devin
  child leaves the main chain and visible siblings available.
- **Paths.** A path covers itself and its descendants. A listed symlink covers its own path and
  the target it had when the list was loaded. A listed path that cannot be checked, for example
  because a parent directory denies permission, makes the command fail. Either Codex rollout path
  covers both `.jsonl` and `.jsonl.zst`.
- **Companions.** Listing a Droid `settings.json`, a Cursor chat folder or an Antigravity
  conversation file can hide the session even if that file is absent. A database's `-wal`,
  `-shm` and `-journal` paths also cover the database.
- **Shared metadata.** Listing the Codex title index or Antigravity summary database removes
  that source of metadata. `forget` clears sessions that used it. The next refresh can index
  them again using the remaining sources.

Slugline checks possible Cursor, Droid and Antigravity companions before opening a transcript in
the shared archive to identify its format. A listed companion can hide another agent's archived
transcript. Listing a live Antigravity folder alone leaves archive copies outside it visible.
To cover a copy, list its ref, its path or a matching companion.

List separate forks, subagents and moved files whose names lack the listed ID. A hard link to a
listed file is covered while the listed path exists.
Codex threads started from a session can contain copies of its text and need their own refs.

## Remove text that is already indexed

```sh
slimetrail forget --exclude-file held.json
```

`forget` deletes the listed sessions from the index for every agent and every set of store roots,
without opening a transcript or an agent's database. It takes its sessions from the list alone.
It rejects `--session` and ignores `--agent`, `--scope` and the other filters. For Antigravity,
it follows the parent and root refs stored in each index namespace, including path-excluded parents
whose ID appears in a child's stored metadata. A ref can match through a child even if the parent
itself was never indexed.

```json
{"version":1,"incomplete":false,"diagnostics":[],"data":{"removed":2,"indexes_removed":0,"unmatched":["claude:0b1c"],"unrecognized_files":[]}}
```

| Field | Meaning |
|---|---|
| `removed` | How many sessions it removed. An Antigravity conversation counts once, also when `forget` removed only its stored parent links: the index can hold those without text, and an unlisted conversation that names a listed one loses its links but stays indexed. |
| `indexes_removed` | How many index files it deleted because another version wrote them or they were unusable. |
| `unmatched` | List entries that matched no indexed session or stored parent link, paths with symlinks resolved. |
| `unrecognized_files` | Files in the index directory that slimetrail did not create, such as a backup you made. It leaves them alone, and they can hold listed text. |

**Check `unmatched`.** The exit code is 0 even if nothing matched. A ref appears there when no
indexed session, descendant, dependency or stored parent link matches it. Check the ID and
`--index-dir`. The index knows a file by the path it had when indexed, so list a session's ID as well
as its path. If an earlier run was stopped or failed after it had removed a session, that session's
entry appears there too. Use `forget --check` to see whether the index is clear.

**If the index was filled without a list, or under a list with entries the current list lacks,**
`forget` can miss Antigravity descendants of a listed conversation. Run `slimetrail index` with the
list as well; [`forget --check`](#check-whether-the-index-holds-listed-sessions) says whether that
is still needed.

It rewrites the index file, so the text cannot be recovered from deleted search postings, free pages
or the write-ahead log. It also deletes index files of other slimetrail versions and leftover
database copies. This needs the index to itself at the start and the end. `forget` waits up to 60 s for
other slimetrail processes, then fails with exit 2. Listed text can then still be in the file, and the
next run goes on. Before the new file replaces the
old one, slimetrail checks that it holds no text without a session, and fails with exit 2 if it does.
An empty list changes nothing.

Every other command clears the index too before it answers, if that has not been done for the current
list yet. It waits up to 60 s for other processes, then fails with exit 2. `tail` does so only
when an index exists.

On a large index this can take minutes. A query spends up to 240 s on it. If that is not enough, it
fails with exit 2 and keeps the work done so far. A command that is stopped keeps its work as well, so
the next one goes on from there. Many programs stop a command after five minutes, so the query ends
before that and can say what is left. To finish without that limit, run `slimetrail index` with the
same list.

When a query cannot finish, a background process does. On an index of 1 GiB or more, the query starts
it before the long part, so the work goes on even if the query is stopped. `tail` starts it only for a
[session that disappeared](#when-a-session-disappears-from-its-store).

Commands without a list, and commands whose list was cleared before, can use the index meanwhile. Once
clearing has removed a listed session from the index, every command with a list waits for it or helps. A query
that was already waiting to update the index can still answer, without the listed sessions and with
exit 1.

### When a session disappears from its store

When you delete or move a session's file, its text goes from the index as well. If your list has not
changed, queries do not wait for that. They answer at once with an informational
[`index_clearing`](json.md#informational-diagnostics) note, and a background process clears the index,
whatever its size. The deleted session is not part of any result, count or excerpt.

- **A successful query is no proof that the text is gone from the files.** Use `forget --check` for
  that. It says `"clear"` only when the clearing is done.
- Until then `sessions` and `timeline` read new entries from the transcripts, as `search` does.
- If part of a store cannot be read meanwhile, or an agent is over the build limit, indexed sessions
  whose files cannot be seen are left out, and the answer is incomplete. Once the clearing is done, they
  show again.
- A query can wait some seconds when the clearing needs the index to itself. If other commands use the
  index without any pause, the clearing waits for its last step until there is one.
- If the background process cannot start, the same query clears the index before it answers. The next
  query does so if that process failed, or if three in a row did not finish. It shows any error.
- `slimetrail index` and `forget` always clear the index before they report success.
- An older release that uses the same index clears it before it answers. After it wrote to the index, the
  next deletion makes one query of this release wait too.

Every query still waits if you added an entry that was not cleared yet, or if a run without the list
indexed a listed session again.

### Moved files

**The exception is a file that moved to a listed path after it was indexed, when its session ID
is not listed.** The index still has its text under the old path, which the list does not match, so
`forget`, `read`, `entries` and `tail` leave it there. It goes when `index`, `search`, `sessions`
or `timeline` next updates that agent after reading its whole store; `search` does this in the
background, after it answers. Until then results can still include the text, for example while part
of the store cannot be read, or when `sessions` or `timeline`
[skip that agent](index.md#refreshes-before-answering). To remove it at once, list the ID too and
run `slimetrail forget`.

### Disk space

Allow about as much free space as the index uses for a full rewrite. `forget` rewrites the index
every time. Other commands clear the text in place, by merging full-text segments and removing free
pages and the write-ahead log. They rewrite the file once if an older release wrote to it last.
Commands do this after entries are added to the list, when a run without the list has indexed a listed
session, and when a refresh drops a session that a list entry could match, which any path entry could.
Deleting an unlisted file-backed session when the list contains only session IDs needs no clearing.

### After adding to the list

Run `forget` or `slimetrail index` first so that the next search does not wait
for it. `forget` also names entries that match nothing. `index` lets other commands use the index for
most of the time.

### Check whether the index holds listed sessions

```sh
slimetrail forget --check --exclude-file held.json --format json
```

`forget --check` inspects the index without writing anything, scrubbing, or opening a transcript or
agent database. Like `forget`, it requires an exclusion list and rejects `--session`. It reports
counts only, with no session IDs or paths:

```json
{"version":1,"incomplete":false,"diagnostics":[],"data":{"status":"clear","sessions":0}}
{"version":1,"incomplete":false,"diagnostics":[],"data":{"status":"holds","sessions":2}}
{"version":1,"incomplete":false,"diagnostics":[],"data":{"status":"not_checked","sessions":null,"reason":"other_index_versions"}}
```

| Field | Meaning |
|---|---|
| `status` | `"clear"`, `"holds"`, or `"not_checked"`. |
| `sessions` | `0` when `"clear"`, the count of matching sessions (`>= 1`) when `"holds"`, counted like `removed`, and `null` when `"not_checked"` (distinct from `0`). |
| `reason` | Present only when `status` is `"not_checked"`: `"not_cleared"` (no matching rows, but `exclusions.json` does not record that the current list was cleared, so deleted text may remain in search postings or free pages, or an Antigravity session was indexed before its ID or an ancestor's could be checked, or under a list with entries the current list lacks, see below), `"other_index_versions"` (index files from another slimetrail version or layout are present), `"index_busy"` (another process holds the index lock past the 5 s wait, an uncheckpointed WAL or journal exists, leftover sidecars exist without the database file, or staged snapshots are present), or `"index_unavailable"` (the index directory or files cannot be accessed, verified, or locked). |

**Antigravity sessions indexed without a list or under a different list.** A run without a list does
not read the parent links in the conversation databases. Likewise, a run under another list can
hide an intermediate conversation (by path, companion or summary path, or a filename ID match) and
omit a descendant's parent link from the index. In either case, `forget` does not open agent
databases or summaries, so it cannot discover the hidden link and leaves the descendant's text in
the index. A search with the list never returns that text. While the index holds such a session,
`forget --check` reports `"not_cleared"`, also right after `forget`. One `slimetrail index` with the
list settles it: it reads the links and removes the text, including when other sessions are partly
readable. It also removes sessions that it cannot check, for example because their database is
unreadable, and reads them again once it can. If the index also holds sessions from other store
folders, run it once with each configuration that uses the index. If the Antigravity folder as a
whole cannot be read, the answer stays `"not_cleared"` until it can, or until you delete the index
directory.

`forget --check` waits up to 5 s for another slimetrail process holding the index lock before
reporting `"index_busy"`. It never reports `"clear"` when it cannot verify the index. It exits `0`
for all three statuses and `2` for invalid arguments (such as a missing or malformed exclusion list).

## Limits

- An unlisted shared database can be copied in full to a private directory. Queries filter
  excluded session payloads before loading or hashing them. Listing the database or any of its
  sidecars prevents the copy.
- The Codex title index and Antigravity history can be read and filtered by ID; excluded titles are
  dropped in memory and never written to output or the index. To avoid opening a Codex store's
  `session_index.jsonl` at all, list the file path or set `title_index = false` on that store in
  [`[stores]`](index.md#additional-session-folders).
- Antigravity discovery can see a parent or root recorded only in the native database, or hidden by
  an earlier list with entries the current list lacks. `forget` and reads from an existing index
  know it only after a run with the current list. Until then, run `slimetrail index` with the list
  or list the descendant's ref too.
- With Antigravity refs on the list, a partial or failed inventory omits unseen Antigravity
  sessions, and a refresh, also one that a search starts, removes those that a partial one left out
  from the index. When a build is deferred, only observed sessions indexed under the same list can
  appear. A busy writer can also limit results to sessions indexed under the same list.
  These results still report incomplete coverage.
- Only the index directory in use is cleared. Backups, other `--index-dir` locations and your own
  copies of slimetrail's output are not.
- The list is compared with names as they are when slimetrail looks. A listed file that is moved to a
  name the list does not cover is no longer covered by its path.
- Under an ID-only list (no `paths` entries), manually moving an already-indexed file whose internal
  session ID is unlisted into a listed session's folder or renaming it to contain a listed ID cannot
  be distinguished from deleting that file without entering or opening excluded paths. Its rows are
  still deleted from the index so nothing is returned, while unreachable text in the private index
  remains until the next rewrite (for example `slimetrail forget`). List the target path as well if
  you move files into a quarantine folder.
- A result that is incomplete because another process is refreshing the index may lack the
  `sessions_excluded` note. The sessions are left out all the same.
- The index stores serialized prior exclusion lists in an internal `policies` table (and the
  matched subset for complete Antigravity inventories in `policy_matches`) only while indexed rows
  still reference them; entries are pruned once those rows are refreshed or forgotten.
  While a deleted session is being cleared, an internal `pending_drops` table holds the entries that are
  not cleared again yet.
- slimetrail 0.4.0 and older ignore the list.
- slimetrail 0.8.0 and older can leave deleted search postings of an Antigravity descendant whose
  database became unreadable, and `forget --check` cannot see them. Run `slimetrail forget` with the
  list once after you update.
