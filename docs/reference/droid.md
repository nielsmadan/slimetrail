# Droid

**Store.** Session JSONL under `$HOME/.factory/sessions` (`FACTORY_HOME_OVERRIDE` replaces `HOME`),
with a companion settings file per session.

**Read.** Session messages, tools and metadata, live or ringleader-archived with the settings beside
the transcript.

**Format marker.** `session_start`.

**Settings.** Automation and exec settings decide whether a session's prompts count as a person's.
The settings file is part of the session's fingerprint: a change to it forces a full reparse instead
of an append.

**Appends.** A transcript that only grew is parsed from where the last parse stopped.

**Evidence.** Synthetic fixtures generated from the check-agent-logs reader; see
[overview](overview.md#how-the-evidence-was-established).
