# Claude Code

**Store.** Project JSONL transcripts under `~/.claude/projects` (or `CLAUDE_CONFIG_DIR/projects`),
one file per session, with child sessions beside them.

**Read.** Messages, tool calls and results, metadata, titles and child sessions. Archived Claude
transcripts in the ringleader archive are read as archived Claude sessions; other agents' archived
transcripts go to their own readers, never to Claude.

**Format marker.** Message and title records.

**Child sessions.** A subagent writes `<session>/subagents/agent-<id>.jsonl` and a workflow agent
writes `<session>/subagents/workflows/<workflow>/agent-<id>.jsonl`. Both repeat the parent's
`sessionId` and carry their own `agentId`, which becomes the child's id; a transcript directly in
`subagents` without one uses its file stem.

**Automation.** `isSidechain` sessions and `isMeta` or hook records are marked automated.

**Duplicates.** A string `toolUseResult` often repeats the same record's `tool_result` block. Both
are stored and readable, but the duplicate is never scored, in either coverage.

**Timeline.** Child sessions with parent provenance or under a `subagents` path are excluded from
timeline spans, matching the check-agent-logs reference. A subagent marker without a parent or path
does not exclude a session.

**Appends.** A transcript that only grew is parsed from where the last parse stopped.

**Evidence.** Synthetic fixtures generated from the check-agent-logs reader; see
[overview](overview.md#how-the-evidence-was-established). The workflow agent layout was checked
against a local store's directory layout on 2026-12-12 with Claude Code 2.1.346.
