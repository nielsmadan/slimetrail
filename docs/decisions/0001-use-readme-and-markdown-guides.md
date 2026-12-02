# 0001 — Use a README with linked Markdown guides

**Status:** accepted

**Recorded:** 2026-12-01

## Context

Slimetrail's README had grown into the whole manual: every flag, store root, index rule and
diagnostic sat in long paragraphs on one page, mixed with build instructions and links to builder
documents. Pratfall, a sibling CLI by the same maintainer, settled on a short README with linked
task guides, and the user asked for slimetrail to follow that standard.

## Decision

Use the README as the introduction and quick reference. Keep task-oriented user guides in
`docs/user/`, a few builder guides directly under `docs/`, external store evidence in
`docs/reference/`, decisions in `docs/decisions/`, and repeatable manual measurements in
`docs/tests/`. Harvest durable knowledge from completed plans, reviews and QA output, then remove
the working documents. Maintain plain repository Markdown without a site build.

## Consequences

- Documentation changes travel with the code, with no site dependencies or publication step.
- User instructions, implementation details and version-specific external evidence have separate
  owners.
- Readers use repository search and links rather than site search.
- Builders must keep relative links valid when moving files; passing code checks do not establish
  link validity.

See the current [documentation map](../overview.md) for entry points.
