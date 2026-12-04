#[allow(dead_code)]
mod support;
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use slimetrail::{
    index::{self, IndexSession},
    sources::{
        CachedSource, Discovery, DiscoveryCache, ParsedSession, RawSession, Source, source_for,
    },
    *,
};
use std::{collections::BTreeSet, fs, os::unix::fs::PermissionsExt, path::Path};
use support::{context_at, opencode_session, opencode_store as store};

fn context(base: &Path) -> Context {
    context_at(base).without_codex_home().build()
}

fn session(
    connection: &Connection,
    id: &str,
    parent: Option<&str>,
    fork: Option<&str>,
    title: &str,
) {
    connection
        .execute(
            "INSERT INTO session_v2(id,parent_id,fork_session_id,directory,path,title,time_created,time_updated,time_archived) VALUES(?,?,?,?,?,?,?,?,NULL)",
            params![id, parent, fork, "/fixture/project", "", title, 1_786_356_000_000_i64, 1_786_356_300_000_i64],
        )
        .unwrap();
}

fn message(connection: &Connection, session: &str, id: &str, seq: i64, kind: &str, data: &Value) {
    connection
        .execute(
            "INSERT INTO session_message(id,session_id,type,seq,time_created,time_updated,data) VALUES(?,?,?,?,?,?,?)",
            params![id, session, kind, seq, 1_786_356_000_000_i64 + seq, 1_786_356_000_000_i64 + seq, data.to_string()],
        )
        .unwrap();
}

fn part(connection: &Connection, session: &str, message: &str, ordinal: i64, data: &Value) {
    connection
        .execute(
            "INSERT INTO session_part(message_id,session_id,ordinal,type,time_created,time_updated,data) VALUES(?,?,?,?,?,?,?)",
            params![message, session, ordinal, data["type"].as_str(), 1_786_356_100_000_i64 + ordinal, 1_786_356_100_000_i64 + ordinal, data.to_string()],
        )
        .unwrap();
}

fn mapping_session(connection: &Connection) {
    session(connection, "main", None, None, "OpenCode title");
    message(
        connection,
        "main",
        "m1",
        1,
        "user",
        &json!({"text":"needle opencode café 🦀","files":[{"ignored":true}],"time":{"created":1_786_356_001_000_i64}}),
    );
    message(
        connection,
        "main",
        "m2",
        2,
        "assistant",
        &json!({
            "time":{"created":1_786_356_002_000_i64},
            "content":[{"type":"text","text":"Inline answer"}]
        }),
    );
    part(
        connection,
        "main",
        "m2",
        0,
        &json!({"type":"reasoning","text":"Consider paths","state":{"native":true},"providerState":{"secret":true}}),
    );
    part(
        connection,
        "main",
        "m2",
        1,
        &json!({"type":"text","text":"Part answer","state":{"native":true},"providerState":{"secret":true}}),
    );
    part(
        connection,
        "main",
        "m2",
        2,
        &json!({
            "type":"tool",
            "name":"exec",
            "state":{
                "status":"completed",
                "input":{"command":"echo needle"},
                "content":[
                    {"type":"text","text":"needle result"},
                    {"type":"image","data":"not indexed as text"}
                ]
            },
            "providerState":{"secret":true}
        }),
    );
}

fn discover(source: &dyn Source, ctx: &Context) -> Discovery {
    source.discover(ctx, &DiscoveryCache::default()).unwrap()
}

fn parse(source: &dyn Source, raw: &RawSession) -> (ParsedSession, Vec<Entry>) {
    let mut entries = Vec::new();
    let parsed = source
        .parse(raw, &mut |entry| {
            entries.push(entry);
            Ok(())
        })
        .unwrap();
    (parsed, entries)
}

fn parsed(ctx: &Context, id: &str) -> (ParsedSession, Vec<Entry>) {
    let source = source_for(ctx, Agent::Opencode).unwrap();
    let found = discover(source.as_ref(), ctx);
    let raw = found.sessions.iter().find(|r| r.key.id == id).unwrap();
    parse(source.as_ref(), raw)
}

fn shape(entries: &[Entry]) -> Vec<(String, Kind, Option<String>, bool, String)> {
    entries
        .iter()
        .map(|entry| {
            (
                entry.role.clone(),
                entry.kind,
                entry.subtype.clone(),
                entry.automated,
                entry.text.clone(),
            )
        })
        .collect()
}

fn opencode() -> BTreeSet<Agent> {
    BTreeSet::from([Agent::Opencode])
}

fn refreshed(ctx: &Context, options: &RefreshOptions<'_>) -> (u64, u64, u64, u64) {
    let result = refresh(ctx, &opencode(), options).unwrap();
    assert!(!result.incomplete, "{:?}", result.diagnostics);
    assert_eq!(result.diagnostics, []);
    let stats = result.data.unwrap();
    (
        stats.discovered,
        stats.reused,
        stats.reparsed,
        stats.removed,
    )
}

fn queried(ctx: &Context) -> (IndexSession, IndexStats) {
    let mut index = IndexSession::open(ctx).unwrap();
    let result = index.refresh(&opencode(), &RefreshOptions::QUERY).unwrap();
    assert_eq!(result.diagnostics, []);
    (index, result.data.unwrap())
}

fn texts(index: &IndexSession, id: &str) -> Vec<String> {
    let mut found = Vec::new();
    index
        .visit_entries(
            &SessionKey {
                agent: Agent::Opencode,
                id: id.into(),
            },
            &mut |entry| {
                found.push(entry.text);
                Ok(())
            },
        )
        .unwrap();
    found
}

fn entry_texts(entries: &[Entry]) -> Vec<&str> {
    entries.iter().map(|entry| entry.text.as_str()).collect()
}

#[test]
fn opencode_maps_messages_parts_inline_content_and_tool_results() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    mapping_session(&store(&ctx));
    let (parsed, entries) = parsed(&ctx, "main");
    assert!(parsed.complete, "{:?}", parsed.diagnostics);
    assert_eq!(parsed.session.title.as_deref(), Some("OpenCode title"));
    assert_eq!(parsed.session.title_origin, Some(TitleOrigin::Native));
    assert_eq!(
        parsed.session.cwd.as_deref(),
        Some(Path::new("/fixture/project"))
    );
    assert_eq!(parsed.session.started_at, Some(1_786_356_000_000));
    assert_eq!(parsed.session.source_updated_at, Some(1_786_356_300_000));
    assert_eq!(
        shape(&entries),
        [
            (
                "user",
                Kind::Message,
                None,
                false,
                "needle opencode café 🦀"
            ),
            (
                "assistant",
                Kind::Meta,
                Some("reasoning"),
                false,
                "Consider paths"
            ),
            ("assistant", Kind::Message, None, false, "Part answer"),
            (
                "assistant",
                Kind::Tool,
                Some("tool_call"),
                false,
                "exec\n{\"command\": \"echo needle\"}"
            ),
            (
                "tool",
                Kind::Tool,
                Some("tool_result"),
                false,
                "needle result"
            ),
            ("assistant", Kind::Message, None, false, "Inline answer"),
        ]
        .map(|(role, kind, subtype, automated, text)| {
            (
                role.to_string(),
                kind,
                subtype.map(str::to_string),
                automated,
                text.to_string(),
            )
        })
    );
    assert_eq!(entries[3].tool_name.as_deref(), Some("exec"));
    assert_eq!(entries[4].searchable, Searchable::ToolResult);
    assert_eq!(entries[0].timestamp, Some(1_786_356_001_000));
    assert_eq!(
        entries
            .iter()
            .map(|entry| entry.source_id.as_str())
            .collect::<Vec<_>>(),
        ["m1", "m2:0", "m2:1", "m2:2", "m2:2:result", "m2:inline-0"]
    );
    assert!(entries.iter().all(|entry| !entry.text.contains("secret")));
}

#[test]
fn opencode_type_specific_meta_shell_skips_and_unknowns() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let connection = store(&ctx);
    session(&connection, "main", None, None, "Types");
    for (seq, kind, data) in [
        (
            1,
            "synthetic",
            json!({"text":"synthetic text","time":{"created":1_786_356_001_000_i64}}),
        ),
        (2, "system", json!({"text":"system text"})),
        (3, "skill", json!({"text":"skill text"})),
        (
            4,
            "compaction",
            json!({"status":"completed","summary":"compact summary"}),
        ),
        (
            5,
            "compaction",
            json!({"status":"running","summary":"not yet"}),
        ),
        (6, "shell", json!({"command":"echo hi","output":"hi"})),
        (7, "idle", json!({"text":"ignored"})),
        (8, "agent-switched", json!({"text":"ignored"})),
        (9, "model-switched", json!({"text":"ignored"})),
        (10, "location-switched", json!({"text":"ignored"})),
        (
            11,
            "future-kind",
            json!({"text":"future text","providerState":{"secret":true}}),
        ),
    ] {
        message(&connection, "main", &format!("m{seq}"), seq, kind, &data);
    }
    let (parsed, entries) = parsed(&ctx, "main");
    assert!(parsed.complete, "{:?}", parsed.diagnostics);
    assert_eq!(
        shape(&entries),
        [
            (
                "meta",
                Kind::Meta,
                Some("synthetic"),
                true,
                "synthetic text"
            ),
            ("meta", Kind::Meta, Some("system"), true, "system text"),
            ("meta", Kind::Meta, Some("skill"), true, "skill text"),
            (
                "meta",
                Kind::Meta,
                Some("compaction"),
                true,
                "compact summary"
            ),
            ("user", Kind::Tool, Some("shell"), false, "echo hi\nhi"),
            ("meta", Kind::Meta, Some("future-kind"), true, "future text"),
        ]
        .map(|(role, kind, subtype, automated, text)| {
            (
                role.to_string(),
                kind,
                subtype.map(str::to_string),
                automated,
                text.to_string(),
            )
        })
    );
    assert_eq!(entries[4].tool_name.as_deref(), Some("shell"));
}

#[test]
fn opencode_error_tool_output_uses_error_message() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let connection = store(&ctx);
    session(&connection, "main", None, None, "Errors");
    message(&connection, "main", "m1", 1, "assistant", &json!({}));
    part(
        &connection,
        "main",
        "m1",
        0,
        &json!({"type":"tool","name":"exec","state":{"status":"error","input":{"command":"bad"},"error":{"message":"command failed"}}}),
    );
    let (_, entries) = parsed(&ctx, "main");
    assert_eq!(
        shape(&entries),
        [
            (
                "assistant".into(),
                Kind::Tool,
                Some("tool_call".into()),
                false,
                "exec\n{\"command\": \"bad\"}".into()
            ),
            (
                "tool".into(),
                Kind::Tool,
                Some("tool_result".into()),
                false,
                "command failed".into()
            ),
        ]
    );
    assert_eq!(entries[1].searchable, Searchable::ToolResult);
}

#[test]
fn opencode_child_is_automated_and_fork_is_independent() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let connection = store(&ctx);
    opencode_session(&connection, "parent", "parent prompt");
    session(&connection, "child", Some("parent"), None, "Child title");
    message(
        &connection,
        "child",
        "cm1",
        1,
        "user",
        &json!({"text":"child prompt"}),
    );
    session(&connection, "fork", None, Some("parent"), "Fork title");
    message(
        &connection,
        "fork",
        "fm1",
        1,
        "user",
        &json!({"text":"copied prompt"}),
    );
    let (child, child_entries) = parsed(&ctx, "child");
    assert_eq!(
        child.session.parent,
        Some(SessionKey {
            agent: Agent::Opencode,
            id: "parent".into()
        })
    );
    assert_eq!(child_entries.len(), 1);
    assert!(child_entries.iter().all(|entry| entry.automated));
    let (fork, fork_entries) = parsed(&ctx, "fork");
    assert_eq!(fork.session.parent, None);
    assert_eq!(fork_entries[0].text, "copied prompt");
    assert!(!fork_entries[0].automated);
}

#[test]
fn opencode_title_cwd_archive_and_timestamp_fallbacks() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let connection = store(&ctx);
    session(&connection, "main", None, None, "  ");
    connection
        .execute(
            "UPDATE session_v2 SET path='subdir', time_archived=1786356400000 WHERE id='main'",
            [],
        )
        .unwrap();
    message(
        &connection,
        "main",
        "m1",
        1,
        "user",
        &json!({"text":"derived opencode title"}),
    );
    let (parsed, entries) = parsed(&ctx, "main");
    assert_eq!(
        parsed.session.title.as_deref(),
        Some("derived opencode title")
    );
    assert_eq!(parsed.session.title_origin, Some(TitleOrigin::Derived));
    assert_eq!(
        parsed.session.cwd.as_deref(),
        Some(Path::new("/fixture/project"))
    );
    assert!(parsed.session.archived);
    assert_eq!(entries[0].timestamp, Some(1_786_356_000_001));
}

#[test]
fn opencode_reuses_unchanged_snapshot_and_rereads_changes() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let connection = store(&ctx);
    opencode_session(&connection, "main", "initial prompt");
    let source = source_for(&ctx, Agent::Opencode).unwrap();
    let initial = discover(source.as_ref(), &ctx);
    let cache = DiscoveryCache {
        by_source: initial
            .sessions
            .iter()
            .map(|raw| {
                (
                    raw.source.clone(),
                    CachedSource {
                        key: raw.key.clone(),
                        source: raw.source.clone(),
                        dependencies: raw.dependencies.clone(),
                        fingerprint: raw.fingerprint.clone(),
                        state: None,
                    },
                )
            })
            .collect(),
        verify: false,
    };
    let unchanged = source.discover(&ctx, &cache).unwrap();
    assert_eq!(unchanged.sessions.len(), 1);
    assert!(unchanged.sessions.iter().all(|raw| raw.snapshot.is_none()));
    connection
        .execute("UPDATE session_v2 SET title='Renamed'", [])
        .unwrap();
    let changed = source.discover(&ctx, &cache).unwrap();
    assert!(changed.sessions.iter().all(|raw| raw.snapshot.is_some()));
    assert_eq!(
        parse(source.as_ref(), &changed.sessions[0])
            .0
            .session
            .title
            .as_deref(),
        Some("Renamed")
    );
}

#[test]
fn opencode_malformed_rows_are_diagnosed_without_indexing_payloads() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let connection = store(&ctx);
    opencode_session(&connection, "main", "good prompt");
    connection
        .execute(
            "INSERT INTO session_part(message_id,session_id,ordinal,type,data) VALUES('main-m1','main',0,'text','not json')",
            [],
        )
        .unwrap();
    let (parsed, entries) = parsed(&ctx, "main");
    assert!(!parsed.complete);
    assert_eq!(parsed.diagnostics[0].code, "malformed_records");
    assert_eq!(entry_texts(&entries), ["good prompt"]);
}

#[test]
fn opencode_missing_legacy_and_pending_migration_discovery_states() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let source = source_for(&ctx, Agent::Opencode).unwrap();
    let missing = discover(source.as_ref(), &ctx);
    assert!(missing.complete_agents.is_empty());
    assert_eq!(missing.diagnostics[0].code, "source_unavailable");

    fs::create_dir_all(&ctx.roots.opencode_legacy_storage).unwrap();
    let legacy_dir = discover(source.as_ref(), &ctx);
    assert_eq!(legacy_dir.diagnostics[0].code, "unsupported_legacy_store");
    assert_eq!(
        legacy_dir.diagnostics[0].message,
        "OpenCode 1.x storage is unsupported; start OpenCode 2 once to migrate it"
    );

    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    fs::create_dir_all(ctx.roots.opencode_db.parent().unwrap()).unwrap();
    Connection::open(&ctx.roots.opencode_db)
        .unwrap()
        .execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE session(id TEXT); INSERT INTO session VALUES('legacy')")
        .unwrap();
    let legacy_db = discover(source.as_ref(), &ctx);
    assert_eq!(legacy_db.diagnostics[0].code, "unsupported_legacy_store");

    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let connection = store(&ctx);
    opencode_session(&connection, "main", "visible during migration");
    connection
        .execute_batch(
            "INSERT INTO session(id) VALUES('legacy');
             INSERT INTO kv(key,value,time_created,time_updated) VALUES('migration.v1-v2','{\"phase\":\"sessions\"}',1,1)",
        )
        .unwrap();
    let pending = discover(source.as_ref(), &ctx);
    assert!(pending.complete_agents.is_empty());
    assert_eq!(pending.diagnostics[0].code, "migration_pending");
    assert_eq!(pending.sessions.len(), 1);
}

#[test]
fn opencode_pending_revert_excludes_undone_suffix_until_cleared() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let connection = store(&ctx);
    session(&connection, "main", None, None, "Revert");
    for (seq, text) in [
        (1, "kept prompt"),
        (2, "undone prompt"),
        (3, "assistant answer"),
        (4, "later prompt"),
    ] {
        message(
            &connection,
            "main",
            &format!("m{seq}"),
            seq,
            if seq == 3 { "assistant" } else { "user" },
            &json!({"text": text, "content": [{"type":"text","text":text}]}),
        );
    }
    connection
        .execute(
            r#"UPDATE session_v2 SET revert='{"messageID":"m2"}' WHERE id='main'"#,
            [],
        )
        .unwrap();
    let (_, entries) = parsed(&ctx, "main");
    assert_eq!(entry_texts(&entries), ["kept prompt"]);
    connection
        .execute("UPDATE session_v2 SET revert=NULL WHERE id='main'", [])
        .unwrap();
    let (_, entries) = parsed(&ctx, "main");
    assert_eq!(
        entry_texts(&entries),
        [
            "kept prompt",
            "undone prompt",
            "assistant answer",
            "later prompt"
        ]
    );
    connection
        .execute(
            r#"UPDATE session_v2 SET revert='{"messageID":"missing"}' WHERE id='main'"#,
            [],
        )
        .unwrap();
    let (_, entries) = parsed(&ctx, "main");
    assert_eq!(entry_texts(&entries).len(), 4);
}

#[test]
fn opencode_setting_or_clearing_revert_reparses_in_a_query_refresh() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let connection = store(&ctx);
    opencode_session(&connection, "main", "kept prompt");
    message(
        &connection,
        "main",
        "m2",
        2,
        "user",
        &json!({"text":"undone prompt"}),
    );
    assert_eq!(refreshed(&ctx, &RefreshOptions::QUERY), (1, 0, 1, 0));
    connection
        .execute(
            r#"UPDATE session_v2 SET revert='{"messageID":"m2"}' WHERE id='main'"#,
            [],
        )
        .unwrap();
    assert_eq!(refreshed(&ctx, &RefreshOptions::QUERY), (1, 0, 1, 0));
    let (index, _) = queried(&ctx);
    assert_eq!(texts(&index, "main"), ["kept prompt"]);
    drop(index);
    connection
        .execute("UPDATE session_v2 SET revert=NULL WHERE id='main'", [])
        .unwrap();
    assert_eq!(refreshed(&ctx, &RefreshOptions::QUERY), (1, 0, 1, 0));
    let (index, _) = queried(&ctx);
    assert_eq!(texts(&index, "main"), ["kept prompt", "undone prompt"]);
}

#[test]
fn opencode_two_schema_without_session_part_reads_inline_content() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let connection = store(&ctx);
    connection.execute("DROP TABLE session_part", []).unwrap();
    session(&connection, "main", None, None, "Inline legacy");
    message(
        &connection,
        "main",
        "m1",
        1,
        "assistant",
        &json!({"content":[{"type":"text","text":"inline legacy answer"}],"time":{"created":1_786_356_001_000_i64}}),
    );
    let (parsed, entries) = parsed(&ctx, "main");
    assert!(parsed.complete, "{:?}", parsed.diagnostics);
    assert_eq!(entries[0].text, "inline legacy answer");
    assert_eq!(entries[0].source_id, "m1:inline-0");
}

#[test]
fn opencode_unsupported_columns_are_source_unavailable() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    fs::create_dir_all(ctx.roots.opencode_db.parent().unwrap()).unwrap();
    Connection::open(&ctx.roots.opencode_db)
        .unwrap()
        .execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE session_v2(id TEXT); CREATE TABLE session_message(id TEXT);")
        .unwrap();
    let source = source_for(&ctx, Agent::Opencode).unwrap();
    let broken = discover(source.as_ref(), &ctx);
    assert!(broken.complete_agents.is_empty());
    assert_eq!(broken.diagnostics[0].code, "source_unavailable");
}

fn two_sessions(ctx: &Context) -> Connection {
    let connection = store(ctx);
    opencode_session(&connection, "a", "first prompt");
    opencode_session(&connection, "b", "second prompt");
    assert_eq!(refreshed(ctx, &RefreshOptions::QUERY), (2, 0, 2, 0));
    connection
}

#[test]
fn opencode_added_message_reparses_only_its_session() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let connection = two_sessions(&ctx);
    message(
        &connection,
        "b",
        "b-m2",
        2,
        "user",
        &json!({"text":"later prompt"}),
    );
    assert_eq!(refreshed(&ctx, &RefreshOptions::QUERY), (2, 1, 1, 0));
    let (index, stats) = queried(&ctx);
    assert_eq!((stats.reused, stats.reparsed), (2, 0));
    assert_eq!(texts(&index, "b"), ["second prompt", "later prompt"]);
    assert_eq!(texts(&index, "a"), ["first prompt"]);
}

#[test]
fn opencode_part_delete_reinsert_is_detected_even_with_the_same_count() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let connection = store(&ctx);
    opencode_session(&connection, "a", "first prompt");
    opencode_session(&connection, "b", "second prompt");
    message(&connection, "a", "a-assistant", 2, "assistant", &json!({}));
    part(
        &connection,
        "a",
        "a-assistant",
        0,
        &json!({"type":"text","text":"original part"}),
    );
    message(&connection, "b", "b-assistant", 2, "assistant", &json!({}));
    part(
        &connection,
        "b",
        "b-assistant",
        0,
        &json!({"type":"text","text":"other part"}),
    );
    assert_eq!(refreshed(&ctx, &RefreshOptions::QUERY), (2, 0, 2, 0));
    connection
        .execute_batch(
            "DELETE FROM session_part WHERE message_id='a-assistant' AND ordinal=0;
             INSERT INTO session_part(message_id,session_id,ordinal,type,time_created,time_updated,data) VALUES('a-assistant','a',0,'text',1786356100000,1786356100000,'{\"type\":\"text\",\"text\":\"original part\"}')",
        )
        .unwrap();
    assert_eq!(refreshed(&ctx, &RefreshOptions::QUERY), (2, 1, 1, 0));
}

#[test]
fn opencode_in_place_edit_is_found_only_by_the_verification_sweep() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let connection = two_sessions(&ctx);
    assert_eq!(refreshed(&ctx, &RefreshOptions::FULL), (2, 2, 0, 0));
    connection
        .execute(
            "UPDATE session_message SET data=? WHERE session_id='b' AND seq=1",
            [json!({"text":"rewritten prompt"}).to_string()],
        )
        .unwrap();
    let (index, stats) = queried(&ctx);
    assert_eq!((stats.reused, stats.reparsed), (2, 0));
    assert_eq!(texts(&index, "b"), ["second prompt"]);
    drop(index);
    assert_eq!(refreshed(&ctx, &RefreshOptions::FULL), (2, 1, 1, 0));
    let (index, stats) = queried(&ctx);
    assert_eq!((stats.reused, stats.reparsed), (2, 0));
    assert_eq!(texts(&index, "b"), ["rewritten prompt"]);
    assert_eq!(texts(&index, "a"), ["first prompt"]);
    drop(index);
    assert_eq!(refreshed(&ctx, &RefreshOptions::FULL), (2, 2, 0, 0));
    let stored = Connection::open(ctx.index_dir.join(index::DATABASE))
        .unwrap()
        .prepare("SELECT json_extract(state,'$.state.kind'), length(json_extract(state,'$.state.sha256')) FROM sources WHERE agent='opencode'")
        .unwrap()
        .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(stored, vec![("content".to_string(), 64); 2]);
}

fn visible(index: &IndexSession) -> Vec<String> {
    let mut found = Vec::new();
    index
        .visit_sessions(&mut |session| {
            found.push(session.key.id);
            Ok(())
        })
        .unwrap();
    found
}

fn clone_raw(raw: &RawSession) -> RawSession {
    RawSession {
        key: raw.key.clone(),
        source: raw.source.clone(),
        dependencies: raw.dependencies.clone(),
        fingerprint: raw.fingerprint.clone(),
        snapshot: raw.snapshot.clone(),
        resume: raw.resume.clone(),
    }
}

#[test]
fn opencode_migration_completion_matrix() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let connection = store(&ctx);
    opencode_session(&connection, "main", "visible during migration");
    let source = source_for(&ctx, Agent::Opencode).unwrap();
    connection
        .execute_batch(
            "INSERT INTO session(id) VALUES('legacy');
             INSERT INTO kv(key,value,time_created,time_updated) VALUES('migration.v1-v2','{\"phase\":\"completed\"}',1,1)",
        )
        .unwrap();
    let completed = discover(source.as_ref(), &ctx);
    assert!(completed.complete_agents.contains(&Agent::Opencode));
    assert_eq!(completed.diagnostics, []);

    connection
        .execute("DELETE FROM kv WHERE key='migration.v1-v2'", [])
        .unwrap();
    let missing = discover(source.as_ref(), &ctx);
    assert_eq!(missing.diagnostics[0].code, "migration_pending");
    assert!(!missing.complete_agents.contains(&Agent::Opencode));

    connection
        .execute_batch(
            "DELETE FROM session;
             INSERT INTO kv(key,value,time_created,time_updated) VALUES('migration.v1-v2','{\"phase\":\"sessions\"}',1,1)",
        )
        .unwrap();
    let empty_legacy = discover(source.as_ref(), &ctx);
    assert!(empty_legacy.complete_agents.contains(&Agent::Opencode));
    assert_eq!(empty_legacy.diagnostics, []);

    connection
        .execute_batch(
            r#"INSERT INTO session(id) VALUES('legacy');
             UPDATE kv SET value=CAST('{"phase":"completed"}' AS BLOB) WHERE key='migration.v1-v2'"#,
        )
        .unwrap();
    let blob = discover(source.as_ref(), &ctx);
    assert_eq!(blob.diagnostics[0].code, "migration_pending");
    assert_eq!(
        blob.diagnostics[0].message,
        "OpenCode has not finished migrating 1.x sessions; start OpenCode 2 to complete it"
    );
}

#[test]
fn opencode_placeholder_titles_are_derived_but_near_misses_are_native() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let connection = store(&ctx);
    for (id, title) in [
        ("new", "New session - 2026-12-03T01:02:03.456Z"),
        ("child", "Child session - 2026-12-03T01:02:03.456Z"),
        ("near", "New session - notes"),
    ] {
        session(&connection, id, None, None, title);
        message(
            &connection,
            id,
            &format!("{id}-m1"),
            1,
            "user",
            &json!({"text": format!("derived {id} title")}),
        );
    }
    for id in ["new", "child"] {
        let (parsed, _) = parsed(&ctx, id);
        assert_eq!(
            parsed.session.title.as_deref(),
            Some(format!("derived {id} title").as_str())
        );
        assert_eq!(parsed.session.title_origin, Some(TitleOrigin::Derived));
    }
    let (near, _) = parsed(&ctx, "near");
    assert_eq!(near.session.title.as_deref(), Some("New session - notes"));
    assert_eq!(near.session.title_origin, Some(TitleOrigin::Native));
}

#[test]
fn opencode_deleted_session_is_removed_by_the_next_complete_refresh() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let connection = two_sessions(&ctx);
    connection
        .execute_batch("DELETE FROM session_message WHERE session_id='b'; DELETE FROM session_part WHERE session_id='b'; DELETE FROM session_v2 WHERE id='b';")
        .unwrap();
    assert_eq!(refreshed(&ctx, &RefreshOptions::QUERY), (1, 1, 0, 1));
    let (index, _) = queried(&ctx);
    assert_eq!(visible(&index), ["a"]);
}

#[test]
fn opencode_time_updated_aggregates_move_the_change_key() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let connection = two_sessions(&ctx);
    message(&connection, "b", "b-assistant", 2, "assistant", &json!({}));
    part(
        &connection,
        "b",
        "b-assistant",
        0,
        &json!({"type":"text","text":"part text"}),
    );
    assert_eq!(refreshed(&ctx, &RefreshOptions::QUERY), (2, 1, 1, 0));
    connection
        .execute(
            "UPDATE session_message SET data=data||' ', time_updated=time_updated+1 WHERE session_id='b' AND seq=1",
            [],
        )
        .unwrap();
    assert_eq!(refreshed(&ctx, &RefreshOptions::QUERY), (2, 1, 1, 0));
    connection
        .execute(
            "UPDATE session_part SET data=data||' ', time_updated=time_updated+1 WHERE session_id='b'",
            [],
        )
        .unwrap();
    assert_eq!(refreshed(&ctx, &RefreshOptions::QUERY), (2, 1, 1, 0));
}

#[test]
fn opencode_in_place_part_edit_is_found_by_the_verification_sweep() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let connection = two_sessions(&ctx);
    message(&connection, "b", "b-assistant", 2, "assistant", &json!({}));
    part(
        &connection,
        "b",
        "b-assistant",
        0,
        &json!({"type":"text","text":"original part"}),
    );
    assert_eq!(refreshed(&ctx, &RefreshOptions::QUERY), (2, 1, 1, 0));
    assert_eq!(refreshed(&ctx, &RefreshOptions::FULL), (2, 2, 0, 0));
    connection
        .execute(
            "UPDATE session_part SET data=? WHERE session_id='b' AND message_id='b-assistant' AND ordinal=0",
            [json!({"type":"text","text":"rewritten part"}).to_string()],
        )
        .unwrap();
    assert_eq!(refreshed(&ctx, &RefreshOptions::QUERY), (2, 2, 0, 0));
    assert_eq!(refreshed(&ctx, &RefreshOptions::FULL), (2, 1, 1, 0));
    let (index, _) = queried(&ctx);
    assert!(texts(&index, "b").contains(&"rewritten part".to_string()));
}

#[test]
fn opencode_shared_snapshots_and_pinned_raw_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let connection = store(&ctx);
    opencode_session(&connection, "a", "first prompt");
    opencode_session(&connection, "b", "second prompt");
    let source = source_for(&ctx, Agent::Opencode).unwrap();
    let initial = discover(source.as_ref(), &ctx);
    assert_eq!(initial.sessions.len(), 2);
    let first = initial.sessions[0].snapshot.as_ref().unwrap();
    let second = initial.sessions[1].snapshot.as_ref().unwrap();
    assert!(std::sync::Arc::ptr_eq(first, second));
    let pinned = clone_raw(&initial.sessions[0]);
    let id = pinned.key.id.clone();
    connection
        .execute(
            "UPDATE session_message SET data=? WHERE session_id=? AND seq=1",
            params![json!({"text":"later replacement"}).to_string(), id],
        )
        .unwrap();
    let (parsed, entries) = parse(source.as_ref(), &pinned);
    assert!(parsed.complete);
    assert_eq!(entry_texts(&entries), ["first prompt"]);
}

#[test]
fn opencode_inline_tool_result_and_upstream_shapes() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let connection = store(&ctx);
    session(&connection, "main", None, None, "Shapes");
    message(
        &connection,
        "main",
        "m1",
        1,
        "assistant",
        &json!({"content":[
            {"type":"reasoning","text":"inline reasoning"},
            {"type":"tool","name":"exec","state":{"status":"completed","input":{"command":"echo hi"},"content":[{"type":"text","text":"inline result"}]}},
            {"type":"tool","name":"exec","state":{"status":"streaming","input":"partial command"}}
        ]}),
    );
    part(
        &connection,
        "main",
        "m1",
        0,
        &json!({"type":"reasoning","text":""}),
    );
    part(
        &connection,
        "main",
        "m1",
        1,
        &json!({"type":"tool","name":"read","state":{"status":"completed","input":{"path":"notes.txt"},"content":[{"type":"file","uri":"file:///notes.txt","mime":"text/plain","name":"notes.txt"}]}}),
    );
    message(
        &connection,
        "main",
        "m2",
        2,
        "shell",
        &json!({"command":"echo hi","output":{"output":"hi","cursor":2,"size":2,"truncated":false}}),
    );
    part(
        &connection,
        "main",
        "m1",
        2,
        &json!({"type":"tool","name":"exec","state":{"status":"error","input":{"command":"bad"},"error":"plain failure"}}),
    );
    let (parsed, entries) = parsed(&ctx, "main");
    assert!(parsed.complete, "{:?}", parsed.diagnostics);
    assert!(
        entries.iter().any(|entry| entry.source_id == "m1:inline-0"
            && entry.subtype.as_deref() == Some("reasoning"))
    );
    assert!(
        entries
            .iter()
            .any(|entry| entry.source_id == "m1:inline-1:result" && entry.text == "inline result")
    );
    assert!(
        entries
            .iter()
            .any(|entry| entry.source_id == "m1:inline-2" && entry.text == "exec\npartial command")
    );
    assert!(!entries.iter().any(|entry| entry.text.trim().is_empty()));
    assert!(entries.iter().any(|entry| entry.text == "notes.txt"));
    assert!(
        entries
            .iter()
            .any(|entry| entry.subtype.as_deref() == Some("shell") && entry.text == "echo hi\nhi")
    );
    assert!(entries.iter().any(|entry| entry.text == "plain failure"));
}

#[test]
fn opencode_discovery_edge_cases_are_source_unavailable_or_malformed() {
    for (name, schema) in [
        ("neither-table", "CREATE TABLE kv(key TEXT)"),
        (
            "unsupported-v2",
            "CREATE TABLE session_v2(id TEXT); CREATE TABLE session_message(id TEXT)",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        fs::create_dir_all(ctx.roots.opencode_db.parent().unwrap()).unwrap();
        Connection::open(&ctx.roots.opencode_db)
            .unwrap()
            .execute_batch(&format!("PRAGMA journal_mode=WAL; {schema}"))
            .unwrap();
        let source = source_for(&ctx, Agent::Opencode).unwrap();
        let found = discover(source.as_ref(), &ctx);
        assert_eq!(found.diagnostics[0].code, "source_unavailable", "{name}");
        assert!(found.complete_agents.is_empty(), "{name}");
    }

    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    fs::create_dir_all(ctx.roots.opencode_db.parent().unwrap()).unwrap();
    fs::write(&ctx.roots.opencode_db, b"not a sqlite database").unwrap();
    let source = source_for(&ctx, Agent::Opencode).unwrap();
    assert_eq!(
        discover(source.as_ref(), &ctx).diagnostics[0].code,
        "source_unavailable"
    );

    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let connection = store(&ctx);
    drop(connection);
    fs::create_dir_all(&ctx.roots.opencode_legacy_storage).unwrap();
    fs::set_permissions(&ctx.roots.opencode_db, fs::Permissions::from_mode(0o000)).unwrap();
    let source = source_for(&ctx, Agent::Opencode).unwrap();
    let found = discover(source.as_ref(), &ctx);
    assert_eq!(found.diagnostics[0].code, "source_unavailable");
}

#[test]
fn opencode_valid_json_nonobjects_are_malformed() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let connection = store(&ctx);
    opencode_session(&connection, "main", "good prompt");
    message(&connection, "main", "array", 2, "user", &json!({}));
    connection
        .execute("UPDATE session_message SET data='[]' WHERE id='array'", [])
        .unwrap();
    message(&connection, "main", "null", 3, "user", &json!({}));
    connection
        .execute("UPDATE session_message SET data='null' WHERE id='null'", [])
        .unwrap();
    connection
        .execute(
            "INSERT INTO session_part(message_id,session_id,ordinal,type,data) VALUES('main-m1','main',1,'text','[]')",
            [],
        )
        .unwrap();
    let (parsed, entries) = parsed(&ctx, "main");
    assert!(!parsed.complete);
    assert_eq!(parsed.diagnostics[0].code, "malformed_records");
    assert_eq!(entry_texts(&entries), ["good prompt"]);
}

#[test]
fn opencode_legacy_keys_states_and_unknown_part_fallbacks() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let connection = store(&ctx);
    session(&connection, "main", None, None, "Fallbacks");
    message(
        &connection,
        "main",
        "m1",
        1,
        "assistant",
        &json!({"content":[
            {"type":"text","text":"inline text","state":{"native":true},"providerState":{"secret":true}},
            {"type":"reasoning","text":"inline reasoning","state":{"native":true},"providerState":{"secret":true}},
            {"type":"tool","name":"exec","state":{"status":"running","input":{"command":"echo hi"}}},
            {"type":"tool","name":"exec","state":{"status":"error","input":{"command":"bad"},"error":{},"content":[{"type":"text","text":"partial output"}]}}
        ]}),
    );
    part(
        &connection,
        "main",
        "m1",
        0,
        &json!({"type":"future-part","text":"unknown part text","providerState":{"secret":true}}),
    );
    let (parsed, entries) = parsed(&ctx, "main");
    assert!(parsed.complete, "{:?}", parsed.diagnostics);
    assert!(entries.iter().all(|entry| !entry.text.contains("secret")));
    assert!(entries.iter().any(|entry| entry.text == "inline text"));
    assert!(entries.iter().any(|entry| entry.text == "inline reasoning"));
    assert!(
        entries
            .iter()
            .any(|entry| entry.text == "exec\n{\"command\": \"echo hi\"}")
    );
    assert!(entries.iter().any(|entry| entry.text == "partial output"));
    assert!(entries.iter().any(|entry| {
        entry.role == "meta"
            && entry.kind == Kind::Meta
            && entry.subtype.as_deref() == Some("future-part")
            && entry.automated
            && entry.text == "unknown part text"
    }));
}

#[test]
fn opencode_child_is_searchable_but_excluded_from_timeline() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let connection = store(&ctx);
    opencode_session(&connection, "main", "parent prompt");
    session(&connection, "child", Some("main"), None, "Child title");
    message(
        &connection,
        "child",
        "child-m1",
        1,
        "user",
        &json!({"text":"opencode child prompt","time":{"created":1_786_356_001_000_i64}}),
    );
    let filter = Filter {
        agents: [Agent::Opencode].into(),
        cwd: "/fixture/project".into(),
        scope: Scope::All,
        kinds: [Kind::Message, Kind::Tool, Kind::Meta].into(),
        ..Filter::default()
    };
    let hits = search(
        &ctx,
        &SearchOptions {
            entry_filter: EntryFilter::default(),
            with_locations: false,
            filter: filter.clone(),
            query: "opencode child prompt".into(),
            regex: false,
            case_mode: CaseMode::Insensitive,
            whole_word: false,
            sort: Sort::Score,
            max_results: 10,
            max_snippets: 1,
            context_chars: 40,
        },
        &RefreshOptions::QUERY,
    )
    .unwrap()
    .data
    .unwrap();
    assert_eq!(hits.results[0].session.key.id, "child");
    let result = timeline(
        &ctx,
        &TimelineOptions {
            filter,
            since: 1_786_320_000_000,
            until: 1_786_406_400_000,
            idle_ms: 1_800_000,
        },
        &RefreshOptions::QUERY,
    )
    .unwrap()
    .data
    .unwrap();
    assert_eq!(
        result
            .sessions
            .iter()
            .map(|session| session.session.key.id.as_str())
            .collect::<Vec<_>>(),
        ["main"]
    );
}
