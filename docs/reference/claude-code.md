# Claude Code

**Store.** Project JSONL transcripts under `~/.claude/projects`. Overrides are
`SESSION_TRACKER_PROJECTS_DIR` and `CLAUDE_CONFIG_DIR/projects`.

**Read.** Messages, tool calls and results, metadata, titles and child sessions from live
projects and recognized Claude transcripts in the ringleader archive.

**Format marker.** Message and title records.

**Child sessions.** A subagent writes `<session>/subagents/agent-<id>.jsonl` and a workflow agent
writes `<session>/subagents/workflows/<workflow>/agent-<id>.jsonl`. In live projects and archives,
`agentId` identifies the child and `sessionId` identifies the parent. A transcript directly in
`subagents` can use its file stem as the child ID.

**Entries.** Slugline splits a system reminder at a block boundary from the surrounding question.
The reminder becomes automated `meta` with subtype `system_reminder`. A wrapped slash command
becomes a `slash_command` message with its name and arguments. Local and shell output becomes
automated `command_output` metadata. Quoted tags in prose and fenced code stay literal.

**Automation and titles.** Sidechains, metadata, task notifications and peer messages carry
automation flags. A native custom title, generated title or slug can supply the session title.
The first eligible user message supplies a fallback. Reminders, task notifications, peer messages
and command output are skipped for that fallback.

**Duplicates.** A string `toolUseResult` often repeats the same record's `tool_result` block. Both
are stored and readable, but the duplicate is never scored, in either coverage.

**Timeline.** Child sessions with parent provenance or under a `subagents` path are excluded from
timeline spans, matching the check-agent-logs reference. A subagent marker without a parent or path
does not exclude a session.

**Appends.** A growing plain transcript can [resume at the last complete newline](../architecture.md#append-mode).

**Evidence.** Synthetic fixtures generated from the check-agent-logs reader; see
[overview](overview.md#how-the-evidence-was-established). The workflow agent layout was checked
against a local store's directory layout on 2026-12-12 with Claude Code 2.1.346.
