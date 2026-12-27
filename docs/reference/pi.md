# Pi

**Store.** Session JSONL under `~/.pi/agent/sessions` (or `PI_SESSIONS_DIR`,
`PI_CODING_AGENT_SESSION_DIR`, `PI_CODING_AGENT_DIR/sessions`).

**Read.** The canonical header ID, messages, tools and metadata, live or ringleader-archived.

**Format marker.** `session`.

**Identity.** The header ID takes precedence over the filename. A parent can come from
`parentSessionId` or `parentSession`. The header and a `subagents` path can mark the session
automated. Unknown records with text can become automated metadata.

**Appends.** A plain transcript can [resume at the last complete newline](../architecture.md#append-mode).

**Evidence.** Synthetic fixtures generated from the check-agent-logs reader; see
[overview](overview.md#how-the-evidence-was-established).
