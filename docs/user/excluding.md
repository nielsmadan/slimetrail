# Keep sessions out

- [Write the list](#write-the-list)
- [Use the list](#use-the-list)
- [What a list matches](#what-a-list-matches)
- [Remove text that is already indexed](#remove-text-that-is-already-indexed)
- [Limits](#limits)

A transcript can contain something that must not be opened or copied, such as a leaked credential
that has not been cleaned up yet. Give slimetrail a list of those sessions: it does not open their
files, index their text or return them, and it deletes what its index already holds.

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
ASCII letters, digits, `-` and `_`; a Devin subagent's has one `/` as well (`devin:ID/AGENT`). List a
session whose ID has any other character by its path. `paths` holds
absolute paths of files or folders; a trailing slash makes no difference, and a path that does not
exist is allowed.

**List both the ID and the path of a session.** With its path alone, archived copies, its subagents'
files, old Claude `agent-*.jsonl` files and a second hard link still show. With its ID alone, a file
whose name does not contain the ID is opened to read its header before it is left out.

A missing file, invalid JSON, an unknown key, version or agent, a mistyped ID, or a relative path
stops the run with exit 2 before slimetrail reads a store, writes anything or prints a result.

## Use the list

Pass it to any command:

```sh
slimetrail search 'connection refused' --scope all --exclude-file held.json
```

Or set it in [`config.toml`](index.md#choose-search-coverage), as an absolute path:

```toml
exclude_file = "/home/me/held.json"
```

When both are set, both lists apply. Prefer the config key: a run without the list indexes the
listed sessions again.

When something was left out, `search`, `sessions`, `timeline` and `index` add a
[`sessions_excluded`](json.md#informational-diagnostics) note. It does not change the exit code.
`read`, `entries` and `tail` fail with exit 2 for a listed session.

**Read the note.** It also names the entries that matched nothing, because a mistyped entry leaves
its session visible: an ID in the wrong case, a `*`, or a space at the end of a path. The entry can
also belong to a session that is gone. `read` and `entries` name such entries too; `tail` does not,
since it looks for its one session only. The note speaks only for the stores the run looked at:

- With `--agent claude`, it does not mention a `codex:` ref or a path in the Codex store.
- It does not mention entries of a store that exists but could not be read.
- A folder that was left out is not searched, so a ref that matched nothing elsewhere is named as
  matching nothing outside such folders.

## What a list matches

Slimetrail decides from names, before it opens anything:

- **A session ref** covers every file and folder in any agent's store, or in the archive, whose name
  contains the ID. That includes archived copies and a Claude session's folder of subagents. It also
  covers that agent's database rows with that ID. A Devin session covers its subagents
  (`devin:ID/AGENT`), whose messages are stored in its rows.
- **A path** covers itself and everything under it. Symlinks are resolved on both sides. A Codex
  rollout and its `.jsonl.zst` copy count as the same path.
- **A listed companion file** covers its session: a Droid `settings.json`, or a Cursor chat folder.
- **A listed metadata file that many sessions share** is treated as missing, for example the Codex
  title index or Antigravity CLI's summary database. Its sessions stay, without what it held.
  `forget` removes the sessions that used the file, and the next index run adds them again.

Subagents, forks and continued sessions are covered only as far as these rules reach. List each one
that has its own ID and file. In particular, listing a Codex session does not cover the threads
started from it: their file names do not contain its ID, and they can hold a copy of its text.

## Remove text that is already indexed

```sh
slimetrail forget --exclude-file held.json
```

`forget` deletes the listed sessions from the index for every agent and every set of store roots,
without opening a transcript or an agent's database. It takes its sessions from the list alone:
`--session` is refused, and `--agent`, `--scope` and the other filters have no effect:

```json
{"version":1,"incomplete":false,"diagnostics":[],"data":{"removed":2,"indexes_removed":0,"unmatched":["claude:0b1c"],"unrecognized_files":[]}}
```

| Field | Meaning |
|---|---|
| `removed` | How many sessions it removed. |
| `indexes_removed` | How many index files it deleted because another version wrote them or they were unusable. |
| `unmatched` | List entries that matched no indexed session, paths with symlinks resolved. |
| `unrecognized_files` | Files in the index directory that slimetrail did not create, such as a backup you made. It leaves them alone, and they can hold listed text. |

**Check `unmatched`.** The exit code is 0 even if nothing matched. An entry is named there when its
session was never indexed or is already gone, but also when the ID is mistyped, `--index-dir` points
elsewhere, or the file was moved after it was indexed. The index knows a file by the path it had
then, so list a session's ID as well as its path.

It rewrites the index file, so the text cannot be recovered from deleted search postings, free pages
or the write-ahead log. It also deletes index files of other slimetrail versions and leftover
database copies. This needs the index to itself: `forget` waits up to 60 s for other slimetrail
processes, then fails with exit 2 and leaves the index as it was. Before the new file replaces the
old one, slimetrail checks that it holds no text without a session, and fails with exit 2 if it does.
An empty list changes nothing.

Every other command does the same before it answers, if the index has not been cleared of the listed
sessions yet. It waits up to 5 s for other processes, then fails with exit 2. `tail` does so only
when an index exists.

Rewriting takes time and free disk space in proportion to the index, not to the list: about as much
space again as the index uses. `forget` rewrites the index every time. Other commands do so once
after entries are added to the list, and then only check the index. They rewrite it again when:

- an indexed session is gone or was moved, since its text could be that of a listed file
- a run without the list has indexed a listed session or dropped any session since
- slimetrail 0.4.0 has updated the index

After adding to the list, run `forget` first so that the next search does not wait for it.

## Limits

- Cursor, Devin, OpenCode and Antigravity CLI keep several sessions in one database. Slimetrail still
  makes a private temporary copy of such a database, unless its path is listed, but does not read
  the rows of listed sessions.
- The Codex title index and Antigravity CLI's shared history files are read line by line. Lines of
  listed sessions are discarded.
- Reading the archive opens the start of each unlisted transcript to learn which agent wrote it.
- If neither a transcript's name nor its folder contains the session ID, slimetrail has to read the
  file's header to learn the ID. It then discards the file. List its path to keep it closed.
- Only the index directory in use is cleared. Backups, other `--index-dir` locations and your own
  copies of slimetrail's output are not.
- The list is compared with names as they are when slimetrail looks. A listed file that is moved to a
  name the list does not cover is no longer covered by its path.
- A result that is incomplete because another process is refreshing the index may lack the
  `sessions_excluded` note. The sessions are left out all the same.
- slimetrail 0.4.0 and older ignore the list.
