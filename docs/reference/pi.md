# Pi

**Store.** Session JSONL under `~/.pi/agent/sessions` (or `PI_SESSIONS_DIR`,
`PI_CODING_AGENT_SESSION_DIR`, `PI_CODING_AGENT_DIR/sessions`).

**Read.** The canonical header ID, messages, tools and metadata, live or ringleader-archived.

**Format marker.** `session`.

**Identity.** A filename guess never replaces a known header identity.

**Appends.** A transcript that only grew is parsed from where the last parse stopped.

**Evidence.** Synthetic fixtures generated from the check-agent-logs reader; see
[overview](overview.md#how-the-evidence-was-established).
