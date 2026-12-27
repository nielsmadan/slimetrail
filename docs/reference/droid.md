# Droid

**Store.** Session JSONL under `$HOME/.factory/sessions` (`FACTORY_HOME_OVERRIDE` replaces `HOME`),
with a companion settings file per session.

**Read.** Session messages, tools and metadata, live or ringleader-archived with the settings beside
the transcript.

**Format marker.** `session_start`.

**Automation.** An `exec` tag in the settings or a `callingSessionId` marks the session
automated. Hook output is automated. Unknown records with text can become automated metadata.
A native title takes precedence. Otherwise a human prompt can supply the title after a hook.

**Appends.** A plain transcript can [resume](../architecture.md#append-mode) after growth.
Changing its settings forces a full read.

**Evidence.** Synthetic fixtures generated from the check-agent-logs reader; see
[overview](overview.md#how-the-evidence-was-established).
