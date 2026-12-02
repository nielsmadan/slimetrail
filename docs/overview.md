# Documentation

The [README](../README.md) is the introduction and quick reference. These Markdown references follow
the Lean profile: a few builder guides, plus separate user guides, external references, decisions
and manual test records.

| I need to… | Start here |
| --- | --- |
| Install slimetrail, search, read sessions, or configure coverage | [User guides](user/overview.md) |
| Parse slimetrail's JSON from another tool | [JSON output](user/json.md) |
| Change refresh, indexing, matching or snapshots | [Architecture and privacy](architecture.md) |
| Check how an agent stores sessions and what slimetrail reads | [Native session stores](reference/overview.md) |
| Add support for another agent | the `add-harness` skill in `.claude/skills/` |
| Migrate a consumer such as ringleader to slimetrail | [Consumers and migration](integrations.md) |
| Understand build cost, search latency and estimates | [Performance](performance.md) |
| Measure search performance and compare with earlier runs | [Search performance procedure](tests/search-performance/README.md) |
| Set up a checkout and run the checks | [Contributing](../CONTRIBUTING.md) |
| Prepare a release or maintain CI | [Release and distribution](release.md) |
| Understand an accepted documentation or architecture choice | [Decisions](decisions/) |

## Maintenance

- User and builder guides describe current behavior and follow code changes.
- `reference/` tracks the agents' stores. Preserve evidence dates and versions; update them only
  after rechecking the store or a probe.
- `decisions/` records accepted choices. Supersede an ADR with a new record rather than rewriting
  it.
- `tests/` holds manual procedures and their recorded runs. Update the procedure; never rewrite a
  recorded run.
- Harvest useful knowledge from completed plans, specs, reviews and QA output, then remove them.
