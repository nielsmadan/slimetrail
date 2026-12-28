#[allow(dead_code)]
mod query_support;
#[allow(dead_code)]
mod support;
use query_support::*;
use serde_json::{Value, json};
use slimetrail::*;
use std::{collections::BTreeSet, fs, ops::ControlFlow};

#[test]
fn reference_search_read_and_timeline_goldens() {
    let dir = tempfile::tempdir().unwrap();
    let base = context(dir.path());
    supported_stores(&base);
    let golden: Value =
        serde_json::from_str(include_str!("fixtures/query/reference.golden.json")).unwrap();
    for coverage in [Coverage::Full, Coverage::Compact] {
        let mut ctx = base.clone().with_coverage(coverage, false);
        ctx.index_dir = dir.path().join(format!("index-{coverage:?}"));
        goldens(&ctx, &golden);
    }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "The Python goldens store fixture scores as floats"
)]
fn goldens(ctx: &Context, golden: &Value) {
    for agent in [
        Agent::Claude,
        Agent::Codex,
        Agent::Cursor,
        Agent::Droid,
        Agent::Pi,
    ] {
        let selected = filter(agent);
        let list = sessions(ctx, &selected, &RefreshOptions::QUERY).unwrap();
        assert!(!list.incomplete, "{:?}", list.diagnostics);
        let session = &list.data.unwrap()[0];
        for query in ["needle", "café", "Native", "title"] {
            let mut opt = options(query);
            opt.filter = selected.clone();
            let result = search(ctx, &opt, &RefreshOptions::QUERY)
                .unwrap()
                .data
                .unwrap();
            let actual = result.results.first().map_or(Value::Null, |hit|json!({"score":hit.score as f64,"matches":hit.matches,"by_kind":hit.by_kind,"snippets":hit.snippets}));
            assert_eq!(
                actual,
                golden[agent.to_string()]["search"][query],
                "{agent} {query}"
            );
        }
        for (name, mode) in [
            ("lite", ReadMode::Lite),
            ("full", ReadMode::Full),
            ("log", ReadMode::Log),
        ] {
            let page = read(
                ctx,
                &session.key,
                &ReadOptions {
                    mode,
                    offset: 0,
                    max_chars: 100_000,
                    window: None,
                },
                &RefreshOptions::QUERY,
            )
            .unwrap()
            .data
            .unwrap();
            assert_eq!(
                page.text,
                golden[agent.to_string()]["read"][name],
                "{agent} {name}"
            );
        }
        let result = timeline(
            ctx,
            &TimelineOptions {
                filter: selected,
                since: ts("2026-08-10T00:00:00Z"),
                until: ts("2026-08-11T00:00:00Z"),
                idle_ms: 1_800_000,
            },
            &RefreshOptions::QUERY,
        )
        .unwrap()
        .data
        .unwrap();
        assert_eq!(
            serde_json::to_value(&result.sessions[0].spans).unwrap(),
            golden[agent.to_string()]["spans"],
            "{agent}"
        );
        assert_eq!(
            serde_json::to_value(&result.daily_active_ms).unwrap(),
            golden[agent.to_string()]["daily"],
            "{agent}"
        );
    }
}

#[test]
fn partial_sources_preserve_results_and_status_across_all_apis() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let path = claude(
        &ctx,
        "one",
        None,
        None,
        &[event("user", "needle", Some("2026-11-16T00:00:00Z"))],
    );
    let valid = fs::read_to_string(&path).unwrap();
    write(&path, &format!("{valid}malformed\n"));
    write(&ctx.roots.pi_sessions, "not a directory");
    let mut opt = options("needle");
    opt.filter.agents.insert(Agent::Pi);
    let found = search(&ctx, &opt, &RefreshOptions::QUERY).unwrap();
    assert!(found.incomplete);
    assert_eq!(found.data.unwrap().count, 1);
    assert_eq!(found.diagnostics.len(), 3);
    assert_eq!(found.diagnostics[2].code, "search_coverage");
    let list = sessions(&ctx, &opt.filter, &RefreshOptions::QUERY).unwrap();
    assert!(list.incomplete);
    assert_eq!(list.data.unwrap().len(), 1);
    let warm = search(&ctx, &options("needle"), &RefreshOptions::QUERY).unwrap();
    assert!(warm.incomplete);
    assert_eq!(warm.data.unwrap().results[0].session.key.id, "one");
    assert_eq!(
        warm.diagnostics
            .iter()
            .map(|d| d.code.as_str())
            .collect::<Vec<_>>(),
        ["malformed_records", "search_coverage"]
    );
    let key = "claude:one".parse().unwrap();
    let mut seen = Vec::new();
    let streamed = entries(&ctx, &key, &RefreshOptions::QUERY, &mut |e| {
        seen.push(e.text);
        Ok(())
    })
    .unwrap();
    assert!(streamed.incomplete);
    assert_eq!(seen, ["needle"]);
    let page = read(
        &ctx,
        &key,
        &ReadOptions {
            mode: ReadMode::Lite,
            offset: 0,
            max_chars: 100,
            window: None,
        },
        &RefreshOptions::QUERY,
    )
    .unwrap();
    assert!(page.incomplete);
    assert!(page.data.is_some());
    let unknown = entries(
        &ctx,
        &"pi:missing".parse().unwrap(),
        &RefreshOptions::QUERY,
        &mut |_| panic!("unavailable source emitted entry"),
    )
    .unwrap();
    assert!(unknown.incomplete);
    assert!(unknown.data.is_none());
    let activity = timeline(
        &ctx,
        &TimelineOptions {
            filter: opt.filter.clone(),
            since: ts("2026-11-16T00:00:00Z"),
            until: ts("2026-11-17T00:00:00Z"),
            idle_ms: 60_000,
        },
        &RefreshOptions::QUERY,
    )
    .unwrap();
    assert!(activity.incomplete);
    assert_eq!(
        activity
            .diagnostics
            .iter()
            .map(|d| d.code.as_str())
            .collect::<BTreeSet<_>>(),
        BTreeSet::from(["malformed_records", "source_unavailable"])
    );
    let data = activity.data.unwrap();
    assert_eq!(data.sessions.len(), 1);
    assert_eq!(data.sessions[0].session.key, key);
    assert_eq!(data.sessions[0].spans[0].human_prompts, 1);
    fs::remove_file(&ctx.roots.pi_sessions).unwrap();
    fs::create_dir_all(&ctx.roots.pi_sessions).unwrap();
    assert!(
        entries(
            &ctx,
            &"pi:missing".parse().unwrap(),
            &RefreshOptions::QUERY,
            &mut |_| Ok(())
        )
        .is_err()
    );
}

#[test]
fn default_selection_refreshes_all_and_callbacks_can_stop() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    supported_stores(&ctx);
    let indexed = refresh(&ctx, &BTreeSet::new(), &RefreshOptions::QUERY).unwrap();
    assert!(!indexed.incomplete, "{:?}", indexed.diagnostics);
    assert_eq!(indexed.data.unwrap().discovered, 8);
    let mut f = filter(Agent::Claude);
    f.agents.clear();
    let listed = sessions(&ctx, &f, &RefreshOptions::QUERY).unwrap();
    assert!(!listed.incomplete, "{:?}", listed.diagnostics);
    assert_eq!(listed.data.unwrap().len(), 8);
    let mut count = 0;
    let result = entries(
        &ctx,
        &"claude:claude-canonical".parse().unwrap(),
        &RefreshOptions::QUERY,
        &mut |_| {
            count += 1;
            Err(Error::InvalidArgument("stopped".into()))
        },
    );
    assert!(result.is_err());
    assert_eq!(count, 1);
}

#[test]
fn dto_conversions_preserve_wire_shapes_and_fractional_minutes() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    claude(
        &ctx,
        "one",
        None,
        None,
        &[
            event("user", "needle", Some("2026-11-16T01:00:00+01:00")),
            event("assistant", "done", Some("2026-11-16T00:00:30Z")),
        ],
    );
    let found = search(&ctx, &options("needle"), &RefreshOptions::QUERY)
        .unwrap()
        .data
        .unwrap();
    let data = serde_json::to_value(dto::SearchDataDto::try_from(&found).unwrap()).unwrap();
    assert_eq!(data["results"][0]["ref"], "claude:one");
    assert_eq!(data["count"], 1);
    let key = "claude:one".parse().unwrap();
    entries(&ctx, &key, &RefreshOptions::QUERY, &mut |e| {
        if e.index == 0 {
            assert_eq!(
                dto::EntryDto::try_from(&e)?.timestamp.as_deref(),
                Some("2026-11-16T01:00:00+01:00")
            );
        }
        Ok(())
    })
    .unwrap();
    let page = read(
        &ctx,
        &key,
        &ReadOptions {
            mode: ReadMode::Log,
            offset: 1,
            max_chars: 3,
            window: None,
        },
        &RefreshOptions::QUERY,
    )
    .unwrap()
    .data
    .unwrap();
    let wire = dto::ReadDataDto::try_from(&page).unwrap();
    assert_eq!(wire.body, "026");
    assert_eq!(wire.next_offset, Some(4));
    let result = timeline(
        &ctx,
        &TimelineOptions {
            filter: filter(Agent::Claude),
            since: ts("2026-11-16T00:00:00Z"),
            until: ts("2026-11-17T00:00:00Z"),
            idle_ms: 60000,
        },
        &RefreshOptions::QUERY,
    )
    .unwrap()
    .data
    .unwrap();
    let wire = dto::TimelineDataDto::try_from(&result).unwrap();
    assert_eq!(wire.sessions[0].active_minutes, 0.5);
    assert_eq!(wire.daily_active_minutes["2026-11-16"], 0.5);
}

fn found(ctx: &Context, options: &SearchOptions) -> SearchResult {
    search(ctx, options, &RefreshOptions::QUERY)
        .unwrap()
        .data
        .unwrap()
}

#[test]
fn thinking_blocks_keep_order_ids_kind_weights_and_read_visibility() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    for agent in [Agent::Claude, Agent::Pi] {
        let blocks = json!([
            {"type":"thinking", "thinking":"reason needle"},
            {"type":"text", "text":"visible needle"},
            {"type":"reasoning", "text":"later needle"},
            {"type":"tool_use", "name":"Shell", "input":"tool needle"}
        ]);
        let path = match agent {
            Agent::Claude => ctx.roots.claude_projects.join("thinking.jsonl"),
            _ => ctx.roots.pi_sessions.join("thinking.jsonl"),
        };
        let values = match agent {
            Agent::Claude => vec![
                json!({"type":"assistant", "sessionId":"thinking", "uuid":"native", "message":{"content":blocks}}),
            ],
            _ => vec![
                json!({"type":"session", "id":"thinking"}),
                json!({"type":"message", "id":"native", "message":{"role":"assistant", "content":blocks}}),
            ],
        };
        records(&path, &values);
        let key = SessionKey {
            agent,
            id: "thinking".into(),
        };
        let mut seen = Vec::new();
        entries(&ctx, &key, &RefreshOptions::QUERY, &mut |entry| {
            seen.push(entry);
            Ok(())
        })
        .unwrap();
        assert_eq!(
            seen.iter()
                .map(|entry| (
                    entry.index,
                    entry.source_id.as_str(),
                    entry.kind,
                    entry.subtype.as_deref()
                ))
                .collect::<Vec<_>>(),
            [
                (0, "native:0", Kind::Meta, Some("reasoning")),
                (1, "native:1", Kind::Message, None),
                (2, "native:2", Kind::Meta, Some("reasoning")),
                (3, "native:3", Kind::Tool, None),
            ]
        );
        let mut opt = options("needle");
        opt.filter = filter(agent);
        let hits = found(&ctx, &opt);
        assert_eq!((hits.results[0].score, hits.results[0].matches), (4, 2));
        opt.filter.kinds = BTreeSet::from([Kind::Meta]);
        let meta = search(&ctx, &opt, &RefreshOptions::QUERY).unwrap();
        assert!(!meta.incomplete);
        assert_eq!(meta.diagnostics[0].code, "coverage_excluded");
        assert_eq!(meta.data.unwrap().count, 0);
        let mut full = ctx.clone().with_coverage(Coverage::Full, false);
        full.index_dir = dir.path().join(format!("full-{agent}"));
        opt.filter.kinds = BTreeSet::new();
        let hits = found(&full, &opt);
        assert_eq!((hits.results[0].score, hits.results[0].matches), (8, 4));
        opt.filter.kinds = BTreeSet::from([Kind::Meta]);
        let meta = found(&full, &opt);
        assert_eq!((meta.results[0].score, meta.results[0].matches), (4, 2));
        let page = |mode| {
            read(
                &ctx,
                &key,
                &ReadOptions {
                    mode,
                    offset: 0,
                    max_chars: 1000,
                    window: None,
                },
                &RefreshOptions::QUERY,
            )
            .unwrap()
            .data
            .unwrap()
            .text
        };
        assert_eq!(
            page(ReadMode::Lite),
            "[assistant/message]\nvisible needle\n\n"
        );
        assert_eq!(
            page(ReadMode::Full),
            "[assistant/meta]\nreason needle\n\n[assistant/message]\nvisible needle\n\n[assistant/meta]\nlater needle\n\n"
        );
    }
}

#[test]
fn search_each_streams_hits_and_returns_what_it_delivered_up_to_a_break() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    for (id, text, time) in [
        ("old", "needle needle needle", "2026-01-01T00:00:00Z"),
        ("mid", "needle", "2026-02-01T00:00:00Z"),
        ("new", "needle needle", "2026-03-01T00:00:00Z"),
    ] {
        claude(&ctx, id, None, None, &[event("user", text, Some(time))]);
    }
    let ids = |hits: &[SearchHit]| {
        hits.iter()
            .map(|hit| hit.session.key.id.clone())
            .collect::<Vec<_>>()
    };
    for (sort, order) in [
        (Sort::Score, ["old", "new", "mid"]),
        (Sort::Recent, ["new", "mid", "old"]),
    ] {
        let mut opt = options("needle");
        opt.sort = sort;
        let mut streamed = Vec::new();
        let all = search_each(&ctx, &opt, &RefreshOptions::QUERY, &mut |hit| {
            streamed.push(hit.clone());
            Ok(ControlFlow::Continue(()))
        })
        .unwrap()
        .data
        .unwrap();
        assert_eq!(ids(&streamed), order, "{sort:?}");
        assert_eq!(ids(&all.results), order, "{sort:?}");
        let mut delivered = Vec::new();
        let stopped = search_each(&ctx, &opt, &RefreshOptions::QUERY, &mut |hit| {
            delivered.push(hit.clone());
            Ok(if delivered.len() == 2 {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            })
        })
        .unwrap()
        .data
        .unwrap();
        assert_eq!(ids(&delivered), order[..2], "{sort:?}");
        assert_eq!(ids(&stopped.results), order[..2], "{sort:?}");
        assert_eq!(stopped.count, 2);
    }
}

#[test]
fn search_each_reads_one_snapshot_while_another_refresh_lands() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    claude(
        &ctx,
        "new",
        None,
        None,
        &[event("user", "needle", Some("2026-03-01T00:00:00Z"))],
    );
    let old = claude(
        &ctx,
        "old",
        None,
        None,
        &[event("user", "needle", Some("2026-01-01T00:00:00Z"))],
    );
    let mut opt = options("needle");
    opt.sort = Sort::Recent;
    let mut delivered = Vec::new();
    search_each(&ctx, &opt, &RefreshOptions::FULL, &mut |hit| {
        delivered.push(hit.session.key.id.clone());
        if delivered.len() == 1 {
            fs::remove_file(&old).unwrap();
            let removed = refresh(
                &ctx,
                &BTreeSet::from([Agent::Claude]),
                &RefreshOptions::QUERY,
            )?;
            assert_eq!(removed.data.unwrap().removed, 1);
        }
        Ok(ControlFlow::Continue(()))
    })
    .unwrap();
    assert_eq!(delivered, ["new", "old"]);
}

#[test]
fn search_each_keeps_located_hits_on_its_pinned_snapshot_until_break() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    for (id, when) in [
        ("new", "2026-03-01T00:00:00Z"),
        ("shifted", "2026-02-01T00:00:00Z"),
        ("old", "2026-01-01T00:00:00Z"),
    ] {
        claude(&ctx, id, None, None, &[event("user", "needle", Some(when))]);
    }
    let mut opt = options("needle");
    opt.sort = Sort::Recent;
    opt.with_locations = true;
    let mut delivered = Vec::new();
    let pinned = search_each(&ctx, &opt, &RefreshOptions::FULL, &mut |hit| {
        assert_eq!(hit.snippet_locations, Some(vec![Some(0)]));
        delivered.push(hit.clone());
        if delivered.len() == 1 {
            claude(
                &ctx,
                "shifted",
                None,
                None,
                &[
                    event("assistant", "inserted first entry", None),
                    event("user", "needle", Some("2026-02-01T00:00:00Z")),
                ],
            );
            let updated = refresh(&ctx, &opt.filter.agents, &RefreshOptions::FULL)?;
            assert_eq!(updated.data.unwrap().reparsed, 1);
            Ok(ControlFlow::Continue(()))
        } else {
            Ok(ControlFlow::Break(()))
        }
    })
    .unwrap()
    .data
    .unwrap();
    assert_eq!(pinned.count, 2);
    assert_eq!(pinned.results, delivered);
    assert_eq!(delivered[1].session.key.id, "shifted");
    let current = found(&ctx, &opt);
    assert_eq!(current.results[1].session.key.id, "shifted");
    assert_eq!(current.results[1].snippet_locations, Some(vec![Some(1)]));
}

#[test]
fn cold_search_preview_only_prefixes_entry_snippets_when_requested() {
    #[derive(Default)]
    struct Preview(std::cell::RefCell<Vec<Option<String>>>);
    impl Observer for Preview {
        fn observe(&self, _: RefreshEvent) {}
        fn cold_search_match(&self, _: &SessionKey, snippet: Option<&str>) {
            self.0.borrow_mut().push(snippet.map(str::to_owned));
        }
    }

    for (with_locations, title, max_snippets, expected) in [
        (false, None, 1, Some("[assistant/message] needle")),
        (true, None, 1, Some("[entry 1] [assistant/message] needle")),
        (true, Some("needle"), 1, Some("[title] needle")),
        (true, None, 0, None),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        claude(
            &ctx,
            "cold",
            title,
            None,
            &[
                event("user", "not matching", None),
                event("assistant", "needle", None),
            ],
        );
        let mut opt = options("needle");
        opt.with_locations = with_locations;
        opt.max_snippets = max_snippets;
        let preview = Preview::default();
        search(
            &ctx,
            &opt,
            &RefreshOptions {
                observer: Some(&preview),
                ..RefreshOptions::QUERY
            },
        )
        .unwrap();
        assert_eq!(preview.0.into_inner(), [expected.map(str::to_owned)]);
    }
}

#[test]
fn search_previews_a_new_store_then_requests_only_its_refresh_after_releasing_the_index() {
    use std::{
        cell::RefCell,
        time::{Duration, SystemTime},
    };

    #[derive(Default)]
    struct Observed {
        preview: RefCell<Vec<String>>,
        emitted: RefCell<Vec<String>>,
        requests: RefCell<Vec<BTreeSet<Agent>>>,
    }
    impl Observer for Observed {
        fn observe(&self, _: RefreshEvent) {}
        fn cold_search_match(&self, key: &SessionKey, _: Option<&str>) {
            assert!(self.emitted.borrow().is_empty());
            self.preview.borrow_mut().push(key.id.clone());
        }
        fn search_needs_refresh(&self, ctx: &Context, agents: &BTreeSet<Agent>) {
            assert_eq!(self.emitted.borrow().len(), 2);
            let lease = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(ctx.index_dir.join("lifecycle.lock"))
                .unwrap();
            lease
                .try_lock()
                .expect("search must release the reader before scheduling writes");
            self.requests.borrow_mut().push(agents.clone());
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    supported_stores(&ctx);
    refresh(&ctx, &BTreeSet::from([Agent::Codex]), &RefreshOptions::FULL).unwrap();
    for (id, when) in [("older", 1), ("newer", 2)] {
        let path = claude(
            &ctx,
            id,
            None,
            None,
            &[event("user", "mixed-store-hit", None)],
        );
        fs::File::open(path)
            .unwrap()
            .set_times(
                fs::FileTimes::new()
                    .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(when)),
            )
            .unwrap();
    }
    let observer = Observed::default();
    let mut opt = options("mixed-store-hit");
    opt.filter.agents.insert(Agent::Codex);
    let status = search_each(
        &ctx,
        &opt,
        &RefreshOptions {
            observer: Some(&observer),
            ..RefreshOptions::QUERY
        },
        &mut |hit| {
            observer
                .emitted
                .borrow_mut()
                .push(hit.session.key.id.clone());
            Ok(ControlFlow::Continue(()))
        },
    )
    .unwrap();
    assert!(!status.incomplete, "{:?}", status.diagnostics);
    assert_eq!(*observer.preview.borrow(), ["newer"]);
    assert_eq!(
        *observer.requests.borrow(),
        [BTreeSet::from([Agent::Claude])]
    );
}

#[test]
fn shared_codex_title_index_diagnostic_is_reported_once() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let rollout = include_str!("fixtures/jsonl/codex.jsonl");
    for id in ["one", "two", "three"] {
        write(
            &ctx.roots.codex_sessions.join(format!("{id}.jsonl")),
            &rollout.replace("codex-canonical", id),
        );
    }
    fs::create_dir_all(&ctx.roots.codex_session_index).unwrap();
    let mut opt = options("needle");
    opt.filter = filter(Agent::Codex);
    let result = search(&ctx, &opt, &RefreshOptions::QUERY).unwrap();
    assert!(result.incomplete);
    assert_eq!(result.data.unwrap().count, 3);
    assert_eq!(
        result
            .diagnostics
            .iter()
            .map(|d| d.code.as_str())
            .collect::<Vec<_>>(),
        ["source_unavailable", "search_coverage"]
    );
}

#[test]
fn unavailable_inventory_can_still_read_a_published_ref_with_an_incomplete_status() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    claude(
        &ctx,
        "one",
        None,
        None,
        &[event("user", "published entry", None)],
    );
    refresh(
        &ctx,
        &BTreeSet::from([Agent::Claude]),
        &RefreshOptions::FULL,
    )
    .unwrap();
    fs::rename(&ctx.roots.claude_projects, dir.path().join("offline")).unwrap();
    write(&ctx.roots.claude_projects, "not a directory");
    let mut texts = Vec::new();
    let result = entries(
        &ctx,
        &"claude:one".parse().unwrap(),
        &RefreshOptions::QUERY,
        &mut |entry| {
            texts.push(entry.text);
            Ok(())
        },
    )
    .unwrap();
    assert!(result.incomplete);
    assert_eq!(texts, ["published entry"]);
    assert_eq!(result.data.unwrap().key.id, "one");
    assert_eq!(result.diagnostics[0].code, "source_unavailable");
}
