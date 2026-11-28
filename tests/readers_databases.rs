#[allow(dead_code)]
mod support;
use rusqlite::Connection;
use serde_json::{Value, json};
use slimetrail::{
    sources::{
        CachedSource, Discovery, DiscoveryCache, ParsedSession, RawSession, Source, source_for,
        sqlite,
    },
    *,
};
use std::{
    fs,
    hash::{Hash, Hasher},
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
};
use support::{an_hour_later, context};

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn cursor(ctx: &Context, id: &str) -> (PathBuf, PathBuf) {
    let transcript = ctx
        .roots
        .cursor_projects
        .join(format!("lossy-slug/agent-transcripts/{id}/{id}.jsonl"));
    write(&transcript, include_str!("fixtures/jsonl/cursor.jsonl"));
    let meta = ctx.roots.cursor_chats.join(format!("hash/{id}/meta.json"));
    write(&meta, &json!({"cwd":"/fixture/project", "title":"Cursor title", "createdAtMs":1_786_356_360_000_i64,"updatedAtMs":1_786_356_480_000_i64}).to_string());
    (transcript, meta)
}

fn cursor_store(meta: &Path, value: &Value) -> Connection {
    let connection = Connection::open(meta.with_file_name("store.db")).unwrap();
    connection
        .execute_batch(
            "PRAGMA journal_mode=WAL; CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT);",
        )
        .unwrap();
    connection
        .execute("INSERT INTO meta VALUES('0', ?)", [hex(value)])
        .unwrap();
    connection
}

fn hex(value: &Value) -> String {
    value
        .to_string()
        .bytes()
        .fold(String::new(), |mut hex, byte| {
            use std::fmt::Write;
            write!(hex, "{byte:02x}").unwrap();
            hex
        })
}

fn empty_cache() -> DiscoveryCache {
    DiscoveryCache::default()
}

fn cached(discovery: &Discovery) -> DiscoveryCache {
    DiscoveryCache {
        by_source: discovery
            .sessions
            .iter()
            .map(|r| {
                (
                    r.source.clone(),
                    CachedSource {
                        key: r.key.clone(),
                        source: r.source.clone(),
                        dependencies: r.dependencies.clone(),
                        fingerprint: r.fingerprint.clone(),
                        state: None,
                    },
                )
            })
            .collect(),
        verify: false,
    }
}

fn discover(source: &dyn Source, ctx: &Context) -> Discovery {
    source.discover(ctx, &empty_cache()).unwrap()
}

fn parse(source: &dyn Source, raw: &RawSession) -> (ParsedSession, Vec<Entry>) {
    let mut entries = Vec::new();
    let parsed = source
        .parse(raw, &mut |e| {
            entries.push(e);
            Ok(())
        })
        .unwrap();
    (parsed, entries)
}

fn files(database: &Path) -> Vec<Option<(u64, Vec<u8>)>> {
    sqlite::dependencies(database)
        .into_iter()
        .map(|p| {
            fs::read(p).ok().map(|bytes| {
                let mut hash = std::collections::hash_map::DefaultHasher::new();
                bytes.hash(&mut hash);
                (hash.finish(), bytes)
            })
        })
        .collect()
}

#[test]
fn cursor_matches_the_reference_golden() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    cursor(&ctx, "main");
    let source = source_for(&ctx, Agent::Cursor).unwrap();
    let discovery = discover(source.as_ref(), &ctx);
    assert_eq!(discovery.complete_agents, [Agent::Cursor].into());
    let (parsed, entries) = parse(source.as_ref(), &discovery.sessions[0]);
    assert!(parsed.complete, "{:?}", parsed.diagnostics);
    assert_eq!(parsed.session.cwd, Some("/fixture/project".into()));
    assert_eq!(parsed.session.title_origin, Some(TitleOrigin::Native));
    assert!(entries.iter().all(|e| e.session == parsed.session.key));
    assert!(entries.iter().all(|e| e.searchable == Searchable::Text));
    let actual: Vec<_> = entries
        .iter()
        .map(|e| json!({"role":e.role,"kind":e.kind,"text":e.text,"timestamp":e.timestamp}))
        .collect();
    let golden = include_str!("fixtures/jsonl/cursor.golden.json");
    assert_eq!(actual, serde_json::from_str::<Vec<Value>>(golden).unwrap());
    assert_eq!(
        parse(source.as_ref(), &discovery.sessions[0]),
        (parsed, entries)
    );
}

fn wal_database(path: &Path) -> Connection {
    let database = Connection::open(path).unwrap();
    database
        .execute_batch(
            "PRAGMA journal_mode=WAL;
            CREATE TABLE items(id INTEGER PRIMARY KEY);
            INSERT INTO items VALUES(1),(2),(3);",
        )
        .unwrap();
    database
}

#[test]
fn wal_snapshot_preserves_sources_and_restricts_private_files() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("source.db");
    let _writer = wal_database(&path);
    let original = files(&path);
    let (snapshot, _) = sqlite::snapshot(&path).unwrap();
    assert_eq!(
        fs::metadata(snapshot.directory.path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert!(
        sqlite::dependencies(&snapshot.database)[2]
            .try_exists()
            .is_ok_and(|exists| !exists)
    );
    let private = sqlite::open(&snapshot).unwrap();
    assert_eq!(
        private
            .query_row("SELECT count(*) FROM items", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        3
    );
    assert_eq!(
        private
            .query_row("PRAGMA query_only", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        1
    );
    assert!(private.execute("DELETE FROM items", []).is_err());
    for entry in fs::read_dir(snapshot.directory.path()).unwrap() {
        assert_eq!(
            entry.unwrap().metadata().unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    drop(private);
    let private_path = snapshot.directory.path().to_path_buf();
    drop(snapshot);
    assert_eq!(files(&path), original);
    assert!(!private_path.exists());
}

#[test]
fn snapshot_copies_are_private_and_byte_identical() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("source.db");
    let _writer = wal_database(&path);
    let sources = sqlite::dependencies(&path);
    assert!(fs::metadata(&sources[1]).unwrap().len() > 0);
    let (snapshot, _) = sqlite::snapshot(&path).unwrap();
    for (source, copy) in sources
        .iter()
        .zip(sqlite::dependencies(&snapshot.database))
        .take(2)
    {
        assert_eq!(fs::read(&copy).unwrap(), fs::read(source).unwrap());
        assert_eq!(
            fs::metadata(&copy).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}

#[test]
fn snapshots_support_wal_without_source_shm_and_readonly_sidecars() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("source.db");
    let _writer = wal_database(&path);
    let dest = dir.path().join("readonly/source.db");
    fs::create_dir(dest.parent().unwrap()).unwrap();
    for (source, target) in sqlite::dependencies(&path)
        .iter()
        .zip(sqlite::dependencies(&dest))
        .take(2)
    {
        fs::copy(source, &target).unwrap();
        fs::set_permissions(target, fs::Permissions::from_mode(0o400)).unwrap();
    }
    let before = files(&dest);
    let (snapshot, _) = sqlite::snapshot(&dest).unwrap();
    let private = sqlite::open(&snapshot).unwrap();
    assert_eq!(
        private
            .query_row("SELECT count(*) FROM items", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        3
    );
    drop(private);
    drop(snapshot);
    assert_eq!(files(&dest), before);
}

#[test]
fn clean_rollback_database_creates_no_source_sidecars() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("source.db");
    Connection::open(&path)
        .unwrap()
        .execute_batch("CREATE TABLE events(value); INSERT INTO events VALUES(42);")
        .unwrap();
    let before = files(&path);
    let (snapshot, _) = sqlite::snapshot(&path).unwrap();
    assert_eq!(
        sqlite::open(&snapshot)
            .unwrap()
            .query_row("SELECT value FROM events", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        42
    );
    drop(snapshot);
    assert_eq!(files(&path), before);
}

#[test]
fn active_journals_and_symlink_dependencies_are_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("source.db");
    Connection::open(&path)
        .unwrap()
        .execute_batch("CREATE TABLE events(value);")
        .unwrap();
    let journal = sqlite::dependencies(&path)[3].clone();
    fs::write(&journal, b"unknown recovery journal").unwrap();
    let before = files(&path);
    assert!(sqlite::snapshot(&path).is_err());
    assert_eq!(files(&path), before);
    fs::remove_file(journal).unwrap();
    let linked = dir.path().join("alias.db");
    symlink(&path, &linked).unwrap();
    assert!(sqlite::snapshot(&linked).is_err());
    let wal = sqlite::dependencies(&path)[1].clone();
    symlink(&path, wal).unwrap();
    assert!(sqlite::snapshot(&path).is_err());
}

#[test]
fn cursor_inherits_child_cwd_and_preserves_missing_companion_state() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let (transcript, meta) = cursor(&ctx, "main");
    let child = transcript.parent().unwrap().join("subagents/child.jsonl");
    write(
        &child,
        "{\"role\":\"user\",\"message\":{\"content\":\"child prompt\"}}\n",
    );
    let source = source_for(&ctx, Agent::Cursor).unwrap();
    let first = discover(source.as_ref(), &ctx);
    assert_eq!(first.sessions.len(), 2);
    let child = first.sessions.iter().find(|r| r.key.id == "child").unwrap();
    let (parsed, entries) = parse(source.as_ref(), child);
    assert!(parsed.complete);
    assert_eq!(parsed.session.cwd, Some("/fixture/project".into()));
    assert_eq!(parsed.session.parent.unwrap().id, "main");
    assert_eq!(parsed.session.title.as_deref(), Some("child prompt"));
    assert!(entries[0].automated);
    fs::remove_file(meta).unwrap();
    let missing = discover(source.as_ref(), &ctx);
    assert!(missing.complete_agents.is_empty());
    let (parsed, entries) = parse(
        source.as_ref(),
        missing
            .sessions
            .iter()
            .find(|r| r.key.id == "main")
            .unwrap(),
    );
    assert!(!parsed.complete);
    assert_eq!(parsed.session.cwd, None);
    assert_eq!(entries[0].text, "needle cursor café 🦀");
}

#[test]
fn cursor_metadata_and_database_only_changes_refresh_subagent_flags() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let (_, meta) = cursor(&ctx, "main");
    let writer = cursor_store(&meta, &json!({"name":"Store title"}));
    let source = source_for(&ctx, Agent::Cursor).unwrap();
    let first = discover(source.as_ref(), &ctx);
    assert!(!parse(source.as_ref(), &first.sessions[0]).1[0].automated);
    let unchanged = source.discover(&ctx, &cached(&first)).unwrap();
    assert!(unchanged.sessions[0].snapshot.is_none());
    writer
        .execute(
            "UPDATE meta SET value=? WHERE key='0'",
            [hex(&json!({"name":"Store title", "subagentInfo":{}}))],
        )
        .unwrap();
    let changed = source.discover(&ctx, &cached(&first)).unwrap();
    assert_ne!(
        first.sessions[0].fingerprint,
        changed.sessions[0].fingerprint
    );
    let (parsed, entries) = parse(source.as_ref(), &changed.sessions[0]);
    assert_eq!(parsed.session.parent, None);
    assert!(entries.iter().all(|e| e.automated));
    let before = files(&meta.with_file_name("store.db"));
    write(
        &meta,
        "{\"cwd\":\"/new/location\",\"title\":\"Changed title\"}",
    );
    let renamed = source.discover(&ctx, &cached(&changed)).unwrap();
    let parsed = parse(source.as_ref(), &renamed.sessions[0]).0;
    assert_eq!(parsed.session.title.as_deref(), Some("Changed title"));
    assert_eq!(parsed.session.cwd, Some("/new/location".into()));
    assert_eq!(files(&meta.with_file_name("store.db")), before);
}

#[test]
fn cursor_partial_transcripts_and_metadata_errors_are_sanitized() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let (transcript, meta) = cursor(&ctx, "main");
    let writer = cursor_store(&meta, &json!({"name":"title"}));
    writer
        .execute("UPDATE meta SET value='private invalid hex'", [])
        .unwrap();
    write(
        &transcript,
        &format!(
            "{}{{\"private incomplete",
            include_str!("fixtures/jsonl/cursor.jsonl")
        ),
    );
    let ctx = an_hour_later(&ctx, &transcript);
    let source = source_for(&ctx, Agent::Cursor).unwrap();
    let discovery = discover(source.as_ref(), &ctx);
    let (parsed, entries) = parse(source.as_ref(), &discovery.sessions[0]);
    assert_eq!(entries.len(), 3);
    assert!(!parsed.complete);
    assert!(parsed.recheck);
    assert_eq!(
        parsed
            .diagnostics
            .iter()
            .map(|d| d.code.as_str())
            .collect::<Vec<_>>(),
        ["metadata_unavailable", "malformed_records"]
    );
}

#[test]
fn unsupported_cursor_text_is_reported_and_transcript_symlinks_are_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let (transcript, _) = cursor(&ctx, "main");
    write(&transcript.with_extension("txt"), "user:\nlegacy data");
    symlink(&transcript, transcript.with_file_name("alias.jsonl")).unwrap();
    let source = source_for(&ctx, Agent::Cursor).unwrap();
    let discovery = discover(source.as_ref(), &ctx);
    assert_eq!(discovery.sessions.len(), 1);
    assert!(discovery.complete_agents.is_empty());
    assert_eq!(discovery.diagnostics[0].code, "unsupported_transcript");
}

#[test]
fn cursor_wrapper_parses_full_month_negative_offsets_and_utc() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let (transcript, _) = cursor(&ctx, "main");
    let source = source_for(&ctx, Agent::Cursor).unwrap();
    for (time, expected) in [
        (
            "November 16, 2026, 1:23 AM (UTC-5:30)",
            "2026-11-16T06:53:00Z",
        ),
        ("Nov 16, 2026, 1:23 PM (UTC)", "2026-11-16T13:23:00Z"),
    ] {
        write(&transcript, &json!({"role":"user","message":{"content":format!("<timestamp>{time}</timestamp>\n<user_query>\ntext\n</user_query>")}}).to_string());
        let discovery = discover(source.as_ref(), &ctx);
        let (_, entries) = parse(source.as_ref(), &discovery.sessions[0]);
        assert_eq!(entries[0].text, "text");
        assert_eq!(entries[0].timestamp_raw.as_deref(), Some(expected));
    }
}

#[test]
fn cursor_companion_directory_symlink_reports_incomplete() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let (_, meta) = cursor(&ctx, "main");
    let unrelated = dir.path().join("unrelated");
    fs::rename(meta.parent().unwrap(), &unrelated).unwrap();
    symlink(&unrelated, ctx.roots.cursor_chats.join("main")).unwrap();
    let source = source_for(&ctx, Agent::Cursor).unwrap();
    let found = source.discover(&ctx, &DiscoveryCache::default()).unwrap();
    assert!(found.sessions.is_empty());
    assert!(found.complete_agents.is_empty());
    assert_eq!(found.diagnostics[0].code, "source_unavailable");
}

#[test]
fn cursor_entries_of_only_tool_results_are_tool_results() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let (transcript, _) = cursor(&ctx, "tools");
    let records = [
        json!({"role":"assistant","message":{"content":[{"type":"tool-call","name":"Shell","input":{"command":"ls"}}]}}),
        json!({"role":"tool","message":{"content":[{"type":"tool-result","result":"one"},{"type":"toolResult","output":"two"},{"type":"tool_result","content":"three"}]}}),
        json!({"role":"assistant","message":{"content":[{"type":"tool_use","name":"Shell","input":"ls"},{"type":"tool_result","content":"mixed"}]}}),
    ];
    write(
        &transcript,
        &records
            .iter()
            .map(|r| r.to_string() + "\n")
            .collect::<String>(),
    );
    let source = source_for(&ctx, Agent::Cursor).unwrap();
    let discovery = discover(source.as_ref(), &ctx);
    let (_, entries) = parse(source.as_ref(), &discovery.sessions[0]);
    assert_eq!(
        entries
            .iter()
            .map(|e| (e.kind, e.searchable))
            .collect::<Vec<_>>(),
        [
            (Kind::Tool, Searchable::Text),
            (Kind::Tool, Searchable::ToolResult),
            (Kind::Tool, Searchable::Text),
        ]
    );
}
