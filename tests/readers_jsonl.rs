#[allow(dead_code)]
mod support;
use serde_json::{Value, json};
use slimetrail::{
    sources::{
        AppendObserver, AppendState, PREFIX_CHUNK, ParsedSession, PrefixCheck, RawSession, Source,
        fingerprint_paths as fingerprint, source_for,
    },
    *,
};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};
use support::{an_hour_later, cached, context, discover, parse};

fn root(ctx: &Context, agent: Agent) -> &Path {
    match agent {
        Agent::Claude => &ctx.roots.claude_projects,
        Agent::Codex => &ctx.roots.codex_sessions,
        Agent::Droid => &ctx.roots.droid_sessions,
        Agent::Pi => &ctx.roots.pi_sessions,
        _ => panic!("file source"),
    }
}
fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}
fn fixture(agent: Agent) -> String {
    fs::read_to_string(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join(format!("tests/fixtures/jsonl/{agent}.jsonl")),
    )
    .unwrap()
}
#[test]
fn checked_in_reference_goldens_match_four_sources() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    for agent in [Agent::Claude, Agent::Codex, Agent::Droid, Agent::Pi] {
        write(
            &root(&ctx, agent).join("project/mismatching-filename.jsonl"),
            &fixture(agent),
        );
        let source = source_for(&ctx.discovery(), agent).unwrap();
        let discovery = discover(source.as_ref(), &ctx);
        assert!(
            discovery.diagnostics.is_empty(),
            "{:?}",
            discovery.diagnostics
        );
        assert_eq!(discovery.sessions.len(), 1);
        let raw = &discovery.sessions[0];
        assert_eq!(raw.key.id, format!("{agent}-canonical"));
        let (parsed, entries) = parse(source.as_ref(), raw);
        assert!(parsed.complete);
        assert_eq!(parsed.session.key, raw.key);
        assert!(
            entries
                .iter()
                .all(|entry| entry.session == parsed.session.key)
        );
        let actual:Vec<Value>=entries.iter().map(|entry|json!({"role":entry.role,"kind":entry.kind,"text":entry.text,"timestamp":entry.timestamp_raw})).collect();
        let expected: Vec<Value> = serde_json::from_str(
            &fs::read_to_string(
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .join(format!("tests/fixtures/jsonl/{agent}.golden.json")),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(actual, expected, "{agent}");
        assert_eq!(parsed.session.cwd, Some("/fixture/project".into()));
        assert_eq!(entries[0].timestamp, Some(1_786_356_180_000));
        assert_eq!(
            parsed.session.title_origin,
            Some(if agent == Agent::Codex {
                TitleOrigin::Derived
            } else {
                TitleOrigin::Native
            })
        );
        if agent == Agent::Codex {
            assert_eq!(parsed.session.parent.unwrap().id, "root-thread");
            assert!(entries.iter().all(|e| e.automated));
            assert_eq!(entries[3].subtype.as_deref(), Some("reasoning"));
        }
    }
}

#[test]
fn malformed_and_truncated_records_preserve_good_entries_and_redact_content() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    for agent in [Agent::Claude, Agent::Codex, Agent::Droid, Agent::Pi] {
        let path = root(&ctx, agent).join("session.jsonl");
        write(
            &path,
            &format!(
                "secret malformed\n{}\n[1]\n{{\"secret unfinished\"",
                fixture(agent)
            ),
        );
        let ctx = an_hour_later(&ctx, &path);
        let source = source_for(&ctx.discovery(), agent).unwrap();
        let discovery = discover(source.as_ref(), &ctx);
        let (parsed, entries) = parse(source.as_ref(), &discovery.sessions[0]);
        assert_ne!(entries, [] as [slimetrail::Entry; 0]);
        assert!(!parsed.complete);
        assert_eq!(parsed.diagnostics.len(), 1);
        assert_eq!(
            parsed.diagnostics[0].message,
            "3 nonempty records were not valid JSON objects"
        );
        assert_eq!(entries[0].session.id, format!("{agent}-canonical"));
    }
}

#[test]
fn ids_indices_and_metadata_stay_stable_across_rereads_and_append() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    for agent in [Agent::Claude, Agent::Codex, Agent::Droid, Agent::Pi] {
        let path = root(&ctx, agent).join("session.jsonl");
        write(&path, &fixture(agent));
        let source = source_for(&ctx.discovery(), agent).unwrap();
        let discovery = discover(source.as_ref(), &ctx);
        let raw = &discovery.sessions[0];
        let (first, entries) = parse(source.as_ref(), raw);
        let expected_ids: &[&str] = match agent {
            Agent::Claude => &["u1:0", "u1:1", "record:2:0", "record:4:0"],
            Agent::Codex => &[
                "record:2:0",
                "record:3:0",
                "record:4:0",
                "record:5:0",
                "record:6:0",
            ],
            Agent::Droid => &["m1:0", "m1:1", "record:3:0"],
            Agent::Pi => &["p1:0", "p1:1", "record:3:0"],
            _ => unreachable!(),
        };
        assert_eq!(
            entries
                .iter()
                .map(|entry| entry.source_id.as_str())
                .collect::<Vec<_>>(),
            expected_ids
        );
        assert_eq!(
            entries.iter().map(|entry| entry.index).collect::<Vec<_>>(),
            (0..entries.len() as u64).collect::<Vec<_>>()
        );
        assert_eq!(parse(source.as_ref(), raw), (first, entries.clone()));
        let appended = match agent {
            Agent::Claude => json!({"type":"user","message":"New"}),
            Agent::Codex => {
                json!({"type":"response_item","payload":{"id":"native-codex","type":"message","role":"user","content":"New"}})
            }
            _ => json!({"type":"message","message":{"role":"user","content":"New"}}),
        };
        writeln!(
            OpenOptions::new().append(true).open(&path).unwrap(),
            "{appended}"
        )
        .unwrap();
        let (_, after) = parse(source.as_ref(), raw);
        assert_eq!(&after[..entries.len()], entries);
        assert_eq!(after.last().unwrap().index, entries.len() as u64);
        assert_eq!(
            after.last().unwrap().source_id,
            if agent == Agent::Codex {
                "native-codex:0".into()
            } else {
                format!("record:{}:0", fixture(agent).lines().count() + 1)
            }
        );
        let ids: std::collections::BTreeSet<_> = after.iter().map(|e| &e.source_id).collect();
        assert_eq!(ids.len(), after.len());
    }
}

#[test]
fn claude_child_identity_parent_and_automation_are_retained() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    write(
        &ctx.roots
            .claude_projects
            .join("project/parent/subagents/agent-child.jsonl"),
        "{\"type\":\"user\",\"sessionId\":\"parent\",\"agentId\":\"child\",\"message\":\"Task\"}\n",
    );
    let source = source_for(&ctx.discovery(), Agent::Claude).unwrap();
    let d = discover(source.as_ref(), &ctx);
    let (p, e) = parse(source.as_ref(), &d.sessions[0]);
    assert_eq!(p.session.key.id, "child");
    assert_eq!(p.session.parent.unwrap().id, "parent");
    assert!(e[0].automated);
}

#[test]
fn locate_reads_only_files_named_after_the_session() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    for id in ["main", "other"] {
        write(
            &ctx.roots
                .claude_projects
                .join(format!("project/{id}.jsonl")),
            &format!("{{\"type\":\"user\",\"sessionId\":\"{id}\",\"message\":\"Hi\"}}\n"),
        );
    }
    let source = source_for(&ctx.discovery(), Agent::Claude).unwrap();
    let key = SessionKey {
        agent: Agent::Claude,
        id: "main".into(),
    };

    let found = source.locate(&ctx.discovery(), &key).unwrap();

    let ids: Vec<_> = found
        .sessions
        .iter()
        .map(|raw| raw.key.id.as_str())
        .collect();
    assert_eq!(ids, ["main"]);
}

#[test]
fn claude_workflow_agents_are_children_of_their_session() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    write(
        &ctx.roots.claude_projects.join("project/parent.jsonl"),
        "{\"type\":\"user\",\"sessionId\":\"parent\",\"message\":\"Main\"}\n",
    );
    write(
        &ctx.roots
            .claude_projects
            .join("project/parent/subagents/workflows/wf_1/agent-worker.jsonl"),
        "{\"type\":\"user\",\"sessionId\":\"parent\",\"agentId\":\"worker\",\"message\":\"Step\"}\n",
    );
    let source = source_for(&ctx.discovery(), Agent::Claude).unwrap();
    let d = discover(source.as_ref(), &ctx);
    let sessions: Vec<_> = d
        .sessions
        .iter()
        .map(|raw| {
            let (p, e) = parse(source.as_ref(), raw);
            (
                p.session.key.id,
                p.session.parent.map(|parent| parent.id),
                e[0].text.clone(),
                e[0].automated,
            )
        })
        .collect();
    assert_eq!(
        sessions,
        [
            ("parent".to_string(), None, "Main".to_string(), false),
            (
                "worker".to_string(),
                Some("parent".to_string()),
                "Step".to_string(),
                true
            ),
        ]
    );
}

#[test]
fn archive_duplicates_prefer_live_then_newest_then_path() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    for agent in [Agent::Claude, Agent::Codex] {
        let live = root(&ctx, agent).join("project/live.jsonl");
        write(&live, &fixture(agent));
        let archive = if agent == Agent::Claude {
            ctx.roots.archive.as_ref().unwrap()
        } else {
            &ctx.roots.codex_archived_sessions
        };
        let copy = archive.join("project/archive.jsonl");
        write(&copy, &fixture(agent));
        let old = SystemTime::UNIX_EPOCH + Duration::from_secs(10);
        fs::File::open(&live).unwrap().set_modified(old).unwrap();
        let source = source_for(&ctx.discovery(), agent).unwrap();
        let d = discover(source.as_ref(), &ctx);
        assert_eq!(d.sessions.len(), 1);
        assert_eq!(d.sessions[0].source, live.to_string_lossy());
        assert!(!parse(source.as_ref(), &d.sessions[0]).0.session.archived);
        fs::remove_file(&live).unwrap();
        let d = discover(source.as_ref(), &ctx);
        assert_eq!(d.sessions.len(), 1);
        assert!(parse(source.as_ref(), &d.sessions[0]).0.session.archived);
        let a = archive.join("project/a.jsonl");
        write(&a, &fixture(agent));
        fs::File::open(&a).unwrap().set_modified(old).unwrap();
        fs::File::open(&copy).unwrap().set_modified(old).unwrap();
        let d = discover(source.as_ref(), &ctx);
        assert_eq!(d.sessions[0].source, a.to_string_lossy());
    }
}

#[test]
fn droid_settings_fingerprint_and_parent_drive_automation() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let path = ctx.roots.droid_sessions.join("btw/child.jsonl");
    write(&path, &fixture(Agent::Droid));
    let source = source_for(&ctx.discovery(), Agent::Droid).unwrap();
    let d = discover(source.as_ref(), &ctx);
    let before = &d.sessions[0];
    assert!(!parse(source.as_ref(), before).1[0].automated);
    write(
        &path.with_extension("settings.json"),
        "{\"tags\":[{\"name\":\"exec\"}]}",
    );
    let d = discover(source.as_ref(), &ctx);
    assert_ne!(before.fingerprint, d.sessions[0].fingerprint);
    assert!(parse(source.as_ref(), &d.sessions[0]).1[0].automated);
    write(
        &path,
        "{\"type\":\"session_start\",\"id\":\"child\",\"callingSessionId\":\"parent\"}\n{\"type\":\"message\",\"message\":{\"role\":\"user\",\"content\":\"Task\"}}\n",
    );
    let d = discover(source.as_ref(), &ctx);
    let (p, e) = parse(source.as_ref(), &d.sessions[0]);
    assert_eq!(p.session.parent.unwrap().id, "parent");
    assert!(e[0].automated);
}

#[test]
fn pi_renames_and_nested_sessions_are_included() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    write(
        &ctx.roots
            .pi_sessions
            .join("project/subagents/date_wrong.jsonl"),
        &format!(
            "{}{{\"type\":\"session_info\",\"name\":\" Renamed\\n session \"}}\n",
            fixture(Agent::Pi)
        ),
    );
    let source = source_for(&ctx.discovery(), Agent::Pi).unwrap();
    let d = discover(source.as_ref(), &ctx);
    let (p, _) = parse(source.as_ref(), &d.sessions[0]);
    assert_eq!(p.session.key.id, "pi-canonical");
    assert_eq!(p.session.title.as_deref(), Some("Renamed  session"));
}

#[test]
fn missing_default_store_is_empty_unreadable_is_incomplete_and_symlinks_are_not_followed() {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let source = source_for(&ctx.discovery(), Agent::Pi).unwrap();
    let d = discover(source.as_ref(), &ctx);
    assert_eq!(d.diagnostics, [] as [slimetrail::Diagnostic; 0]);
    assert!(d.complete_agents.contains(&Agent::Pi));
    assert!(d.sessions.is_empty());
    write(&ctx.roots.pi_sessions, "not a directory");
    let unreadable = discover(source.as_ref(), &ctx);
    assert_eq!(unreadable.diagnostics[0].code, "source_unavailable");
    assert!(unreadable.complete_agents.is_empty());
    fs::remove_file(&ctx.roots.pi_sessions).unwrap();
    fs::create_dir_all(&ctx.roots.pi_sessions).unwrap();
    let outside = dir.path().join("outside");
    write(&outside.join("session.jsonl"), &fixture(Agent::Pi));
    symlink(&outside, ctx.roots.pi_sessions.join("linked")).unwrap();
    symlink(&ctx.roots.pi_sessions, ctx.roots.pi_sessions.join("loop")).unwrap();
    let d = discover(source.as_ref(), &ctx);
    assert_eq!(d.sessions.len(), 0);
    assert!(d.complete_agents.contains(&Agent::Pi));
    assert!(fingerprint(&[ctx.roots.pi_sessions.join("linked")]).is_err());
}

#[test]
fn changed_header_invalidates_cached_identity() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let path = ctx.roots.pi_sessions.join("date_wrong.jsonl");
    write(&path, &fixture(Agent::Pi));
    let source = source_for(&ctx.discovery(), Agent::Pi).unwrap();
    let cache = cached(&discover(source.as_ref(), &ctx));
    let same = source
        .discover_with(&ctx.discovery(), Some(&cache))
        .unwrap();
    assert_eq!(same.sessions[0].key.id, "pi-canonical");
    write(
        &path,
        &fixture(Agent::Pi).replace("pi-canonical", "new-identity"),
    );
    let changed = source
        .discover_with(&ctx.discovery(), Some(&cache))
        .unwrap();
    assert_eq!(changed.sessions[0].key.id, "new-identity");
    assert!(
        parse(source.as_ref(), &changed.sessions[0])
            .1
            .iter()
            .all(|e| e.session.id == "new-identity")
    );
}

#[test]
fn callback_failure_stops_streaming() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    write(
        &ctx.roots.pi_sessions.join("session.jsonl"),
        &fixture(Agent::Pi),
    );
    let source = source_for(&ctx.discovery(), Agent::Pi).unwrap();
    let d = discover(source.as_ref(), &ctx);
    let mut count = 0;
    let result = source.parse(
        &d.sessions[0],
        &slugline::sources::ParseOptions::default(),
        None,
        &mut |_| {
            count += 1;
            Err(slugline::Error::InvalidArgument("stop".into()))
        },
    );
    assert!(result.is_err());
    assert_eq!(count, 1);
}

#[test]
fn completed_last_record_recovers_and_unknown_metadata_stays_searchable() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let path = ctx.roots.claude_projects.join("project/session.jsonl");
    write(
        &path,
        "{\"type\":\"user\",\"sessionId\":\"canonical\",\"message\":\"Hello\"}\n{\"type\":\"future_kind\",\"text\":\"Future metadata\"}\n{\"type\":\"assistant\",\"message\":",
    );
    let ctx = an_hour_later(&ctx, &path);
    let source = source_for(&ctx.discovery(), Agent::Claude).unwrap();
    let d = discover(source.as_ref(), &ctx);
    let (p, e) = parse(source.as_ref(), &d.sessions[0]);
    assert!(!p.complete);
    assert_eq!(e[1].kind, Kind::Meta);
    assert_eq!(e[1].text, "Future metadata");
    write!(
        OpenOptions::new().append(true).open(&path).unwrap(),
        "\"Done\"}}"
    )
    .unwrap();
    let d = discover(source.as_ref(), &ctx);
    let (p, e) = parse(source.as_ref(), &d.sessions[0]);
    assert!(p.complete);
    assert_eq!(e.last().unwrap().text, "Done");
}

#[test]
fn droid_hooks_are_automated_and_malformed_settings_are_explicit() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let path = ctx.roots.droid_sessions.join("project/session.jsonl");
    write(
        &path,
        "{\"type\":\"session_start\",\"id\":\"session\"}\n{\"type\":\"message\",\"message\":{\"role\":\"user\",\"content\":\"Hook output\",\"hookEventName\":\"SessionStart\"}}\n",
    );
    write(&path.with_extension("settings.json"), "malformed secret");
    let source = source_for(&ctx.discovery(), Agent::Droid).unwrap();
    let d = discover(source.as_ref(), &ctx);
    let (p, e) = parse(source.as_ref(), &d.sessions[0]);
    assert!(e[0].automated);
    assert!(!p.complete);
    assert_eq!(p.diagnostics[0].code, "malformed_metadata");
    assert_eq!(p.diagnostics[0].message, "Settings are not a JSON object");
}

#[test]
fn pi_native_tool_result_has_tool_classification_and_name() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    write(
        &ctx.roots.pi_sessions.join("project/session.jsonl"),
        "{\"type\":\"session\",\"id\":\"native\",\"parentSession\":\"/fixture/2026_parent.jsonl\"}\n{\"type\":\"message\",\"message\":{\"role\":\"toolResult\",\"toolName\":\"read\",\"content\":[{\"type\":\"text\",\"text\":\"File contents\"}]}}\n",
    );
    let source = source_for(&ctx.discovery(), Agent::Pi).unwrap();
    let d = discover(source.as_ref(), &ctx);
    let (p, e) = parse(source.as_ref(), &d.sessions[0]);
    assert_eq!(p.session.parent.unwrap().id, "parent");
    assert_eq!(e[0].kind, Kind::Tool);
    assert_eq!(e[0].tool_name.as_deref(), Some("read"));
    assert_eq!(e[0].text, "File contents");
}

#[test]
fn mixed_ringleader_archive_only_admits_identified_claude_records() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    fs::create_dir_all(&ctx.roots.claude_projects).unwrap();
    let archive = ctx.roots.archive.as_ref().unwrap();
    for agent in [Agent::Claude, Agent::Codex, Agent::Droid, Agent::Pi] {
        write(
            &archive.join(format!("project/{agent}.jsonl")),
            &fixture(agent),
        );
    }
    let source = source_for(&ctx.discovery(), Agent::Claude).unwrap();
    let d = discover(source.as_ref(), &ctx);
    assert_eq!(d.sessions.len(), 1);
    assert_eq!(d.sessions[0].key.id, "claude-canonical");
    assert_eq!(d.diagnostics, [] as [slimetrail::Diagnostic; 0]);
    assert!(d.complete_agents.contains(&Agent::Claude));
    write(
        &archive.join("project/unknown.jsonl"),
        "{\"type\":\"unrecognized\",\"text\":\"Unknown source\"}\n",
    );
    write(
        &archive.join("project/broken.jsonl"),
        "broken private content",
    );
    let d = discover(source.as_ref(), &ctx);
    assert_eq!(d.sessions.len(), 1);
    assert_eq!(d.diagnostics.len(), 2);
    assert!(
        d.diagnostics
            .iter()
            .all(|d| d.code == "archive_format_unknown")
    );
    assert!(d.complete_agents.is_empty());
}

#[test]
fn codex_native_names_refresh_for_live_and_archived_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    for archived in [false, true] {
        let path = if archived {
            &ctx.roots.codex_archived_sessions
        } else {
            &ctx.roots.codex_sessions
        }
        .join("session.jsonl");
        write(&path, &fixture(Agent::Codex));
        let source = source_for(&ctx.discovery(), Agent::Codex).unwrap();
        let before = discover(source.as_ref(), &ctx).sessions.remove(0);
        assert!(parse(source.as_ref(), &before).0.complete);
        for name in ["Named thread", "Renamed thread", "", "   "] {
            write(
                &ctx.roots.codex_session_index,
                &format!(
                    "{}\n{}\n",
                    json!({"id":"codex-canonical","thread_name":"Old name"}),
                    json!({"id":"codex-canonical","thread_name":name})
                ),
            );
            let raw = discover(source.as_ref(), &ctx).sessions.remove(0);
            assert_eq!(
                raw.fingerprint == before.fingerprint,
                name.trim().is_empty(),
                "{name:?}"
            );
            let (parsed, _) = parse(source.as_ref(), &raw);
            assert!(parsed.complete);
            if name.trim().is_empty() {
                assert_eq!(parsed.session.title_origin, Some(TitleOrigin::Derived));
            } else {
                assert_eq!(parsed.session.title.as_deref(), Some(name));
                assert_eq!(parsed.session.title_origin, Some(TitleOrigin::Native));
            }
        }
        fs::remove_file(&ctx.roots.codex_session_index).unwrap();
        assert_eq!(
            parse(source.as_ref(), &before).0.session.title_origin,
            Some(TitleOrigin::Derived)
        );
        write(&ctx.roots.codex_session_index, "malformed secret\n");
        assert!(parse(source.as_ref(), &before).0.complete);
        let discovered = discover(source.as_ref(), &ctx);
        assert_eq!(discovered.diagnostics, []);
        assert_eq!(discovered.advisories.len(), 1);
        assert_eq!(discovered.advisories[0].code, "malformed_metadata");
        fs::remove_file(&ctx.roots.codex_session_index).unwrap();
        fs::create_dir(&ctx.roots.codex_session_index).unwrap();
        let parsed = parse(source.as_ref(), &before).0;
        assert!(!parsed.complete);
        assert_eq!(parsed.diagnostics[0].code, "source_unavailable");
        fs::remove_dir(&ctx.roots.codex_session_index).unwrap();
        fs::remove_file(path).unwrap();
    }
}

#[test]
fn codex_structured_tool_values_remain_searchable() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    for (field, subtype) in [
        ("output", "function_call_output"),
        ("output", "custom_tool_call_output"),
        ("arguments", "function_call"),
        ("input", "custom_tool_call"),
    ] {
        for (value, expected) in [
            (
                json!([{"text":"Structured tool output"}]),
                "[{\"text\": \"Structured tool output\"}]",
            ),
            (
                json!({"z":"Object output", "a":false}),
                "{\"z\": \"Object output\", \"a\": false}",
            ),
            (json!(42), "42"),
            (json!(true), "true"),
        ] {
            let record = json!({"type":"response_item","payload":{"type":subtype,field:value}});
            write(
                &ctx.roots.codex_sessions.join("session.jsonl"),
                &format!("{}\n{record}\n", fixture(Agent::Codex)),
            );
            let source = source_for(&ctx.discovery(), Agent::Codex).unwrap();
            let raw = discover(source.as_ref(), &ctx).sessions.remove(0);
            let (parsed, entries) = parse(source.as_ref(), &raw);
            assert!(parsed.complete);
            assert_eq!(entries.last().unwrap().kind, Kind::Tool);
            assert_eq!(entries.last().unwrap().text, expected);
        }
    }
}

#[test]
fn meaningful_metadata_is_preserved_across_agents() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    for agent in [Agent::Claude, Agent::Codex, Agent::Droid, Agent::Pi] {
        let records = [
            json!({"type":"compaction","summary":"Retained summary"}),
            json!({"type":"future","text":"Retained text"}),
            json!({"type":"usage","tokens":42}),
            json!({"type":"structural","id":"ignored"}),
        ];
        let extra = records
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        write(
            &root(&ctx, agent).join("session.jsonl"),
            &format!("{}\n{extra}\n", fixture(agent)),
        );
        let source = source_for(&ctx.discovery(), agent).unwrap();
        let raw = discover(source.as_ref(), &ctx).sessions.remove(0);
        let (_, entries) = parse(source.as_ref(), &raw);
        let meta: Vec<_> = entries
            .iter()
            .filter(|e| e.text.starts_with("Retained"))
            .collect();
        assert_eq!(meta.len(), 2);
        assert!(meta.iter().all(|e| e.kind == Kind::Meta));
        assert_eq!(entries.last().unwrap().text, "Retained text");
    }
}

#[test]
fn pi_empty_and_whitespace_names_clear_native_titles() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    for name in ["", "  \n\r  "] {
        write(
            &ctx.roots.pi_sessions.join("session.jsonl"),
            &format!(
                "{}\n{}\n",
                fixture(Agent::Pi),
                json!({"type":"session_info","name":name})
            ),
        );
        let source = source_for(&ctx.discovery(), Agent::Pi).unwrap();
        let raw = discover(source.as_ref(), &ctx).sessions.remove(0);
        let (parsed, _) = parse(source.as_ref(), &raw);
        assert_eq!(parsed.session.title, None);
        assert_eq!(parsed.session.title_origin, None);
    }
}

fn collect(
    source: &dyn Source,
    raw: &RawSession,
    resume: Option<(&AppendState, PrefixCheck)>,
) -> (slugline::Result<(ParsedSession, AppendState)>, Vec<Entry>) {
    let mut entries = Vec::new();
    let options = resume.map(|(state, _)| state.options()).unwrap_or_default();
    let mut observer = resume.map_or_else(AppendObserver::default, |(state, check)| {
        AppendObserver::resume(state, check)
    });
    let parsed = source.parse(raw, &options, Some(&mut observer), &mut |entry| {
        entries.push(entry);
        Ok(())
    });
    (
        parsed.map(|parsed| {
            let state = observer.finish(&parsed).unwrap();
            (parsed, state)
        }),
        entries,
    )
}

#[test]
fn resume_emits_only_new_entries_and_rejects_rewritten_prefixes() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    for agent in [Agent::Claude, Agent::Codex, Agent::Droid, Agent::Pi] {
        let path = root(&ctx, agent).join("session.jsonl");
        let fixture = fixture(agent);
        write(&path, &fixture);
        let source = source_for(&ctx.discovery(), agent).unwrap();
        let discovery = discover(source.as_ref(), &ctx);
        let (first, entries) = collect(source.as_ref(), &discovery.sessions[0], None);
        let (_, state) = first.unwrap();
        assert_eq!(state.consumed, fixture.len() as u64);
        assert_eq!(state.lines, fixture.lines().count() as u64);
        assert_eq!(state.entries, entries.len() as u64);
        assert_eq!(state.malformed, 0);
        let added = match agent {
            Agent::Claude => {
                json!({"type":"user","timestamp":"2026-08-10T13:00:00Z","message":"resumed prompt"})
            }
            Agent::Codex => {
                json!({"type":"response_item","timestamp":"2026-08-10T13:00:00Z","payload":{"type":"message","role":"user","content":"resumed prompt"}})
            }
            _ => {
                json!({"type":"message","timestamp":"2026-08-10T13:00:00Z","message":{"role":"user","content":"resumed prompt"}})
            }
        };
        writeln!(
            OpenOptions::new().append(true).open(&path).unwrap(),
            "{added}"
        )
        .unwrap();
        let (cold, all) = parse(source.as_ref(), &discovery.sessions[0]);
        let (resumed, tail) = collect(
            source.as_ref(),
            &discovery.sessions[0],
            Some((&state, PrefixCheck::Ends)),
        );
        let (resumed, _) = resumed.unwrap();
        assert_eq!(tail, all[entries.len()..], "{agent}");
        assert_eq!(resumed, cold, "{agent}");
        let original = fs::read_to_string(&path).unwrap();
        let rewritten = original.replacen("Unicode", "Unicodf", 1);
        assert_eq!(rewritten.len(), original.len());
        OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .write_all(rewritten.as_bytes())
            .unwrap();
        let (rejected, emitted) = collect(
            source.as_ref(),
            &discovery.sessions[0],
            Some((&state, PrefixCheck::Ends)),
        );
        assert!(
            matches!(&rejected, Err(slugline::Error::ResumeRejected)),
            "{agent}"
        );
        assert_eq!(emitted, [] as [Entry; 0]);
    }
}

fn rewrite_near(path: &Path, offset: u64) {
    let mut bytes = fs::read(path).unwrap();
    let start = usize::try_from(offset).unwrap();
    let found = start + bytes[start..].iter().position(|b| *b == b'x').unwrap();
    bytes[found] = b'y';
    let mut file = OpenOptions::new().write(true).open(path).unwrap();
    file.write_all(&bytes).unwrap();
}

#[test]
fn query_resumes_verify_the_prefix_ends_and_full_resumes_the_whole_prefix() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let path = ctx.roots.claude_projects.join("project/session.jsonl");
    let record =
        json!({"type":"user","sessionId":"long","message":"x".repeat(4000)}).to_string() + "\n";
    let lines = usize::try_from(5 * PREFIX_CHUNK).unwrap() / record.len() + 1;
    write(&path, &record.repeat(lines));
    let source = source_for(&ctx.discovery(), Agent::Claude).unwrap();
    let raw = discover(source.as_ref(), &ctx).sessions.remove(0);
    let (first, entries) = collect(source.as_ref(), &raw, None);
    let (_, state) = first.unwrap();
    assert_eq!(state.chunks.len(), 6);
    let appended = json!({"type":"user","sessionId":"long","message":"resumed"}).to_string() + "\n";
    OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(appended.as_bytes())
        .unwrap();
    let cold = collect(source.as_ref(), &raw, None).0.unwrap().1;
    let resumed = |check| collect(source.as_ref(), &raw, Some((&state, check)));
    for check in [PrefixCheck::Ends, PrefixCheck::Whole] {
        let (parsed, tail) = resumed(check);
        let spot_checked = check == PrefixCheck::Ends;
        assert_eq!(
            parsed.unwrap().1,
            AppendState {
                spot_checked,
                ..cold.clone()
            }
        );
        assert_eq!(
            tail.iter()
                .map(|e| (e.index, e.text.as_str()))
                .collect::<Vec<_>>(),
            [(entries.len() as u64, "resumed")]
        );
    }
    assert!(!cold.spot_checked);
    assert_eq!(cold.chunks[..5], state.chunks[..5]);
    let rejected = |result: &slugline::Result<(ParsedSession, AppendState)>| {
        matches!(result, Err(slugline::Error::ResumeRejected))
    };
    let original = fs::read(&path).unwrap();
    for offset in [100, state.consumed - PREFIX_CHUNK + 100] {
        rewrite_near(&path, offset);
        assert!(rejected(&resumed(PrefixCheck::Ends).0), "{offset}");
        fs::write(&path, &original).unwrap();
    }
    rewrite_near(&path, 2 * PREFIX_CHUNK + 100);
    assert!(resumed(PrefixCheck::Ends).0.is_ok());
    assert!(rejected(&resumed(PrefixCheck::Whole).0));
}

#[test]
fn torn_final_line_is_excluded_from_state_and_malformed_only_when_old() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let path = ctx.roots.claude_projects.join("project/session.jsonl");
    let fixture = fixture(Agent::Claude);
    write(&path, &format!("{fixture}{{\"type\":\"assistant\",\"mess"));
    let source = source_for(&ctx.discovery(), Agent::Claude).unwrap();
    let raw = &discover(source.as_ref(), &ctx).sessions[0];
    let (parsed, state) = collect(source.as_ref(), raw, None).0.unwrap();
    assert!(parsed.complete);
    assert!(parsed.recheck);
    assert_eq!(parsed.diagnostics, []);

    assert_eq!(state.consumed, fixture.len() as u64);
    assert_eq!(state.malformed, 0);
    let ctx = an_hour_later(&ctx, &path);
    let source = source_for(&ctx.discovery(), Agent::Claude).unwrap();
    let (parsed, state) = collect(source.as_ref(), raw, None).0.unwrap();
    assert_eq!(
        parsed.diagnostics[0].message,
        "1 nonempty records were not valid JSON objects"
    );
    assert!(!parsed.recheck);
    assert_eq!(state.malformed, 0);
}

#[test]
fn readers_classify_tool_results_duplicates_and_mixed_entries() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let message = |role: &str, content: Value| json!({"type":"message","message":{"role":role,"content":content}});
    let cases = [
        (
            Agent::Claude,
            vec![
                json!({"type":"user","sessionId":"s","message":{"content":[{"type":"tool_result","content":"out"}]},"toolUseResult":" out\n"}),
                json!({"type":"user","message":{"content":[{"type":"tool_result","content":"out"}]},"toolUseResult":"different"}),
                json!({"type":"assistant","message":{"content":[{"type":"tool_use","name":"Shell","input":"ls"},{"type":"tool_result","content":"mixed"}]}}),
                json!({"type":"assistant","message":{"content":[{"type":"thinking","thinking":"hm"},{"type":"text","text":"hello"}]}}),
            ],
            vec![
                (Kind::Tool, Searchable::ToolResult),
                (Kind::Tool, Searchable::Duplicate),
                (Kind::Tool, Searchable::ToolResult),
                (Kind::Tool, Searchable::ToolResult),
                (Kind::Tool, Searchable::Text),
                (Kind::Meta, Searchable::Text),
                (Kind::Message, Searchable::Text),
            ],
        ),
        (
            Agent::Codex,
            vec![
                json!({"type":"session_meta","payload":{"id":"s"}}),
                json!({"type":"response_item","payload":{"type":"function_call","name":"exec","arguments":"ls"}}),
                json!({"type":"response_item","payload":{"type":"function_call_output","output":"out"}}),
                json!({"type":"response_item","payload":{"type":"custom_tool_call","name":"patch","input":"diff"}}),
                json!({"type":"response_item","payload":{"type":"custom_tool_call_output","output":"done"}}),
                json!({"type":"response_item","payload":{"type":"message","role":"assistant","content":"hello"}}),
            ],
            vec![
                (Kind::Tool, Searchable::Text),
                (Kind::Tool, Searchable::ToolResult),
                (Kind::Tool, Searchable::Text),
                (Kind::Tool, Searchable::ToolResult),
                (Kind::Message, Searchable::Text),
            ],
        ),
        (
            Agent::Pi,
            vec![
                json!({"type":"session","id":"s"}),
                message("toolResult", json!([{"type":"text","text":"out"}])),
                message(
                    "assistant",
                    json!([{"type":"toolCall","name":"read"},{"type":"text","text":"hello"}]),
                ),
            ],
            vec![
                (Kind::Tool, Searchable::ToolResult),
                (Kind::Tool, Searchable::Text),
                (Kind::Message, Searchable::Text),
            ],
        ),
        (
            Agent::Droid,
            vec![
                json!({"type":"session_start","id":"s"}),
                message("tool", json!("out")),
                message(
                    "user",
                    json!([{"type":"tool_use","name":"Shell","input":"ls"},{"type":"tool_result","content":"mixed"}]),
                ),
            ],
            vec![
                (Kind::Tool, Searchable::ToolResult),
                (Kind::Tool, Searchable::Text),
            ],
        ),
    ];
    for (agent, records, expected) in cases {
        write(
            &root(&ctx, agent).join("project/s.jsonl"),
            &records
                .iter()
                .map(|record| record.to_string() + "\n")
                .collect::<String>(),
        );
        let source = source_for(&ctx.discovery(), agent).unwrap();
        let discovery = discover(source.as_ref(), &ctx);
        let (_, entries) = parse(source.as_ref(), &discovery.sessions[0]);
        assert_eq!(
            entries
                .iter()
                .map(|e| (e.kind, e.searchable))
                .collect::<Vec<_>>(),
            expected,
            "{agent}"
        );
    }
}
