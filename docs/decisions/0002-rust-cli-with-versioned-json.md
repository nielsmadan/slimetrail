# 0002 — A Rust CLI whose external contract is versioned JSON

**Status:** accepted

**Recorded:** 2026-12-01, from the November 2026 design

## Context

Knowledge of agent session formats was duplicated across ringleader, check-agent-logs and
time-reconstruct, each in Python. An alternatives review on 2026-11-15 found no reusable reader:
`@tangle-network/harness-sessions` lacked Cursor support and search or indexing; ATXF
(`leostera/atxf`) addressed transcript exchange; and `coding_agent_session_search` and
`agent-sessions` coupled their readers to application search stacks outside this project's scope.
That review records the original selection, not a current survey.

## Decision

Centralize format knowledge in one Rust CLI, chosen to reduce parsing and process-startup cost.
External consumers call the binary with an argument array and read a versioned JSON envelope,
following ringleader's hooklinesinker integration model. The Rust library is an implementation seam
with no stability promise, and there is no Python import API or PyO3 binding.

## Consequences

- Python consumers need neither a stable Rust API nor platform-specific wheels.
- The [JSON protocol](../user/json.md) version is independent of the crate version and the index
  schema; internal types are not the wire format.
- Shared synthetic expected outputs constrain compatibility while Python readers coexist with the
  Rust implementation; see [integrations](../integrations.md).
- Consumer migrations happen one consumer at a time, outside this repository.
