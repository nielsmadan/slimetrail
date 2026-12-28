#[allow(dead_code)]
mod support;

use rusqlite::{Connection, params};
use serde_json::{Value, json};
use slimetrail::{
    index::{DATABASE, IndexSession},
    sources::{ParsedSession, source_for},
    *,
};
use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

const AGENT: Agent = Agent::Antigravity;
const SECONDS: u64 = 1_786_356_000;

fn varint(mut value: u64) -> Vec<u8> {
    let mut bytes = Vec::new();
    loop {
        let low = u8::try_from(value & 127).unwrap();
        value >>= 7;
        if value == 0 {
            bytes.push(low);
            return bytes;
        }
        bytes.push(low | 128);
    }
}

fn number(field: u64, value: u64) -> Vec<u8> {
    [varint(field << 3), varint(value)].concat()
}

fn bytes(field: u64, value: impl AsRef<[u8]>) -> Vec<u8> {
    let value = value.as_ref();
    [
        varint(field << 3 | 2),
        varint(value.len() as u64),
        value.to_vec(),
    ]
    .concat()
}

fn key(id: &str) -> SessionKey {
    SessionKey {
        agent: AGENT,
        id: id.into(),
    }
}

fn context(root: &Path) -> Context {
    support::context(root).with_scratch_dir(root.join("scratch"))
}

fn filter() -> Filter {
    Filter {
        agents: BTreeSet::from([AGENT]),
        scope: Scope::All,
        ..Filter::default()
    }
}

fn summary(store: &Connection, id: &str, count: u64, workspace: &str, parent: Option<&str>) {
    store.execute("INSERT INTO conversation_summaries(conversation_id,title,step_count,last_modified_time,workspace_uris,parent_conversation_id) VALUES(?, 'Native title', ?, '2026-08-10 10:00:00.123+00:00', ?, ?)", params![id, count, workspace, parent]).unwrap();
}

fn database(ctx: &Context, id: &str) -> Connection {
    let path = ctx.roots.antigravity_data.join("conversations");
    fs::create_dir_all(&path).unwrap();
    let database = Connection::open(path.join(format!("{id}.db"))).unwrap();
    database
        .execute_batch(include_str!("fixtures/antigravity-steps-schema.sql"))
        .unwrap();
    database
}

struct Native {
    index: u64,
    kind: u64,
    field: u64,
    body: Vec<u8>,
    status: u64,
    tool: Option<&'static str>,
}

impl Native {
    fn new(index: u64, kind: u64, field: u64, body: Vec<u8>) -> Self {
        Self {
            index,
            kind,
            field,
            body,
            status: 3,
            tool: None,
        }
    }

    fn user(index: u64, text: &str) -> Self {
        Self::new(index, 14, 19, bytes(2, text))
    }

    fn assistant(index: u64, text: &str) -> Self {
        Self::new(index, 15, 20, bytes(1, text))
    }

    fn insert(self, db: &Connection) {
        let stamp = [number(1, SECONDS + self.index), number(2, 123_000_000)].concat();
        let mut metadata = bytes(1, stamp);
        if let Some(tool) = self.tool {
            metadata.extend(bytes(4, bytes(2, tool)));
        }
        let payload = [
            number(1, self.kind),
            number(4, self.status),
            bytes(5, &metadata),
            bytes(self.field, self.body),
        ]
        .concat();
        db.execute("INSERT INTO steps(idx,step_type,status,metadata,step_payload,step_format) VALUES(?,?,?,?,?,0)", params![self.index, self.kind, self.status, metadata, payload]).unwrap();
    }
}

fn stamp(index: u64) -> String {
    jiff::Timestamp::from_second(i64::try_from(SECONDS + index).unwrap())
        .unwrap()
        .to_string()
}

fn json_step(index: u64, kind: &str, source: &str, content: &str) -> Value {
    json!({"step_index":index,"type":kind,"source":source,"status":"DONE","created_at":stamp(index),"content":content})
}

fn logs(ctx: &Context, id: &str, name: &str, records: &[Value]) -> PathBuf {
    let dir = ctx
        .roots
        .antigravity_data
        .join("brain")
        .join(id)
        .join(".system_generated/logs");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(name);
    fs::write(
        &path,
        records
            .iter()
            .map(|record| record.to_string() + "\n")
            .collect::<String>(),
    )
    .unwrap();
    path
}

fn native_fixture(ctx: &Context) {
    let summaries = support::antigravity_summary(ctx);
    summary(
        &summaries,
        "fork",
        6,
        r#"["file:///fixture/project"]"#,
        None,
    );
    let db = database(ctx, "fork");
    Native::user(0, "inherited prompt").insert(&db);
    Native::assistant(1, "inherited answer").insert(&db);
    Native::user(2, "replacement prompt").insert(&db);
    let call = [bytes(2, "run_command"), bytes(3, r#"{"command":"ls"}"#)].concat();
    Native::new(
        3,
        15,
        20,
        [
            bytes(1, "current reply"),
            bytes(3, "consider files"),
            bytes(7, call),
        ]
        .concat(),
    )
    .insert(&db);
    Native {
        status: 6,
        tool: Some("run_command"),
        ..Native::new(4, 132, 140, bytes(2, bytes(1, "interrupted result")))
    }
    .insert(&db);
    Native::new(5, 23, 30, bytes(5, "compacted summary")).insert(&db);
    let mut planner = json_step(3, "PLANNER_RESPONSE", "MODEL", "current reply");
    planner["thinking"] = json!("consider files");
    planner["tool_calls"] = json!([{"name":"run_command","args":{"command":"ls"}}]);
    let mut running = json_step(4, "GENERIC", "MODEL", "stale running result");
    running["status"] = json!("RUNNING");
    logs(
        ctx,
        "fork",
        "transcript_full.jsonl",
        &[
            json_step(
                2,
                "USER_INPUT",
                "USER_EXPLICIT",
                "<USER_REQUEST>replacement prompt</USER_REQUEST><ADDITIONAL_METADATA>generated context</ADDITIONAL_METADATA>",
            ),
            planner,
            running,
            json_step(
                2,
                "USER_INPUT",
                "USER_EXPLICIT",
                "<USER_REQUEST>rewound prompt</USER_REQUEST>",
            ),
            json_step(
                6,
                "USER_INPUT",
                "USER_EXPLICIT",
                "<USER_REQUEST>removed suffix</USER_REQUEST>",
            ),
        ],
    );
    logs(
        ctx,
        "fork",
        "transcript.jsonl",
        &[json_step(
            2,
            "USER_INPUT",
            "USER_EXPLICIT",
            "<USER_REQUEST>replacement prompt</USER_REQUEST><ADDITIONAL_METADATA>generated context</ADDITIONAL_METADATA>",
        )],
    );
}

fn direct(ctx: &Context, id: &str) -> (ParsedSession, Vec<Entry>) {
    let source = source_for(&ctx.discovery(), AGENT).unwrap();
    let found = source.locate(&ctx.discovery(), &key(id)).unwrap();
    assert_eq!(found.sessions.len(), 1, "{:?}", found.diagnostics);
    let mut entries = Vec::new();
    let parsed = source
        .parse(
            &found.sessions[0],
            &slugline::sources::ParseOptions::default(),
            None,
            &mut |entry| {
                entries.push(entry);
                Ok(())
            },
        )
        .unwrap();
    (parsed, entries)
}

fn texts(entries: &[Entry]) -> Vec<&str> {
    entries.iter().map(|entry| entry.text.as_str()).collect()
}

#[test]
fn antigravity_native_fork_recovers_history_and_rewind_uses_current_steps() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    native_fixture(&ctx);
    let (parsed, entries) = direct(&ctx, "fork");
    assert!(parsed.complete, "{:?}", parsed.diagnostics);
    assert_eq!(parsed.session.parent, None);
    let golden: Value =
        serde_json::from_str(include_str!("fixtures/antigravity-entries.golden.json")).unwrap();
    let actual: Vec<Value> = entries.iter().map(|entry| json!({
        "source_id":entry.source_id,"role":entry.role,"kind":entry.kind,"subtype":entry.subtype,
        "tool_name":entry.tool_name,"automated":entry.automated,"text":entry.text
    })).collect();
    assert_eq!(json!(actual), golden);
    assert_eq!(
        entries.iter().map(|entry| entry.index).collect::<Vec<_>>(),
        (0..9).collect::<Vec<_>>()
    );
    assert_eq!(
        entries[0].timestamp,
        Some(i64::try_from(SECONDS * 1000 + 123).unwrap())
    );
    let tail = tail(
        &ctx,
        &key("fork"),
        &TailOptions {
            max_entries: 3,
            kinds: BTreeSet::new(),
        },
    )
    .unwrap();
    assert!(!tail.incomplete, "{:?}", tail.diagnostics);
    assert_eq!(tail.data.unwrap().entries, entries[6..]);
    assert!(!ctx.index_dir.exists());
    let found = search(
        &ctx,
        &support::search_options("inherited prompt", filter()),
        &RefreshOptions::QUERY,
    )
    .unwrap();
    assert!(!found.incomplete, "{:?}", found.diagnostics);
    assert_eq!(found.data.unwrap().count, 1);
    let removed = search(
        &ctx,
        &support::search_options("rewound prompt", filter()),
        &RefreshOptions::QUERY,
    )
    .unwrap();
    assert_eq!(removed.data.unwrap().count, 0);
}

#[test]
fn antigravity_legacy_full_transcript_recovers_compact_truncation_and_reports_missing_steps() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let db = support::antigravity_summary(&ctx);
    support::antigravity_legacy(&ctx, &db, "old", "complete original prompt");
    let clipped_prompt = "complete \n<truncated 9 bytes>\nprompt";
    let mut clipped = json_step(
        0,
        "USER_INPUT",
        "USER_EXPLICIT",
        &format!("<USER_REQUEST>{clipped_prompt}</USER_REQUEST>"),
    );
    clipped["truncated_fields"] = json!(["content"]);
    logs(&ctx, "old", "transcript.jsonl", &[clipped]);
    let (parsed, entries) = direct(&ctx, "old");
    assert!(parsed.complete);
    assert_eq!(texts(&entries), ["complete original prompt"]);
    fs::remove_file(
        ctx.roots
            .antigravity_data
            .join("brain/old/.system_generated/logs/transcript_full.jsonl"),
    )
    .unwrap();
    let (partial, entries) = direct(&ctx, "old");
    assert!(!partial.complete);
    assert_eq!(texts(&entries), [clipped_prompt]);
    assert_eq!(partial.diagnostics[0].code, "unsupported_transcript");
}

#[test]
fn antigravity_annotation_rename_and_archive_only_reparse_the_changed_conversation() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let db = support::antigravity_summary(&ctx);
    for id in ["one", "two"] {
        support::antigravity_legacy(&ctx, &db, id, "prompt");
    }
    db.execute("INSERT INTO conversations_fts(conversation_id,chunk_index,archived,title,workspace) VALUES('one',-1,0,'Stale title','')", []).unwrap();
    let folder = ctx.roots.antigravity_data.join("annotations");
    fs::create_dir_all(&folder).unwrap();
    let path = folder.join("one.pbtxt");
    fs::write(&path, r#"title:"First \"title\" café" archived:true archival_status_timestamp:{seconds:1786356000}"#).unwrap();
    let chosen = BTreeSet::from([AGENT]);
    let first = refresh(&ctx, &chosen, &RefreshOptions::QUERY).unwrap();
    assert!(!first.incomplete, "{:?}", first.diagnostics);
    let archived = sessions(
        &ctx,
        &Filter {
            archived: Archived::Only,
            ..filter()
        },
        &RefreshOptions::QUERY,
    )
    .unwrap()
    .data
    .unwrap();
    assert_eq!(archived.len(), 1);
    assert_eq!(archived[0].key, key("one"));
    assert_eq!(archived[0].title.as_deref(), Some("First \"title\" café"));
    assert_eq!(archived[0].title_origin, Some(TitleOrigin::Native));
    fs::write(&path, "title:\"Second title\" archived:false").unwrap();
    let changed = refresh(&ctx, &chosen, &RefreshOptions::QUERY).unwrap();
    assert!(!changed.incomplete);
    let stats = changed.data.unwrap();
    assert_eq!((stats.reparsed, stats.reused), (1, 1));
    let list = sessions(
        &ctx,
        &Filter {
            archived: Archived::Exclude,
            ..filter()
        },
        &RefreshOptions::QUERY,
    )
    .unwrap()
    .data
    .unwrap();
    assert_eq!(list.len(), 2);
    assert_eq!(
        list.iter()
            .find(|session| session.key == key("one"))
            .unwrap()
            .title
            .as_deref(),
        Some("Second title")
    );
}

#[test]
fn antigravity_child_entries_are_automated_and_inherit_recorded_parent_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let mut ctx = context(dir.path());
    ctx.roots.antigravity_data = dir.path().join("subagents/agy");
    let db = support::antigravity_summary(&ctx);
    summary(
        &db,
        "parent",
        1,
        r#"["file:///fixture/project%20space"]"#,
        None,
    );
    summary(&db, "child", 1, "", None);
    db.execute(
        "INSERT INTO conversation_parents VALUES('child','parent')",
        [],
    )
    .unwrap();
    db.execute(
        "UPDATE conversation_summaries SET title='' WHERE conversation_id='child'",
        [],
    )
    .unwrap();
    Native::user(0, "parent prompt").insert(&database(&ctx, "parent"));
    Native::user(0, "child prompt").insert(&database(&ctx, "child"));
    let (parsed, child) = direct(&ctx, "child");
    assert!(parsed.complete, "{:?}", parsed.diagnostics);
    assert_eq!(parsed.session.parent, Some(key("parent")));
    assert_eq!(parsed.session.title.as_deref(), Some("child prompt"));
    assert_eq!(
        parsed.session.cwd.as_deref(),
        Some(Path::new("/fixture/project space"))
    );
    assert_eq!(texts(&child), ["child prompt"]);
    assert!(child[0].automated);
    let hits = search(
        &ctx,
        &support::search_options("child prompt", filter()),
        &RefreshOptions::QUERY,
    )
    .unwrap()
    .data
    .unwrap();
    assert_eq!(hits.results[0].session.key, key("child"));
    let activity = timeline(
        &ctx,
        &TimelineOptions {
            filter: filter(),
            since: i64::try_from(SECONDS * 1000 - 1000).unwrap(),
            until: i64::try_from((SECONDS + 60) * 1000).unwrap(),
            idle_ms: 60_000,
        },
        &RefreshOptions::QUERY,
    )
    .unwrap()
    .data
    .unwrap();
    assert_eq!(
        activity
            .sessions
            .iter()
            .map(|session| session.session.key.clone())
            .collect::<Vec<_>>(),
        [key("parent")]
    );
}

fn add_family(ctx: &Context, native: bool, include_parent: bool) {
    let summaries = support::antigravity_summary(ctx);
    for id in ["child", "grandchild", "visible"] {
        summary(&summaries, id, 1, "", None);
        let db = database(ctx, id);
        let text = if id == "visible" {
            "available"
        } else {
            "family secret"
        };
        Native::user(0, text).insert(&db);
        if native && id == "child" {
            db.execute(
                "INSERT INTO trajectory_metadata_blob VALUES('main',?)",
                [bytes(6, "top")],
            )
            .unwrap();
        }
    }
    if include_parent {
        summary(&summaries, "top", 1, "", None);
        Native::user(0, "root").insert(&database(ctx, "top"));
    }
    if !native {
        summaries
            .execute("INSERT INTO conversation_parents VALUES('child','top')", [])
            .unwrap();
    }
    summaries
        .execute(
            "INSERT INTO conversation_parents VALUES('grandchild','child')",
            [],
        )
        .unwrap();
    drop(summaries);
}

#[test]
fn listing_an_antigravity_parent_clears_its_stored_descendants() {
    for (native, include_parent) in [(false, true), (true, false)] {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        add_family(&ctx, native, include_parent);
        let agents = BTreeSet::from([AGENT]);
        let listing = ctx
            .clone()
            .with_exclusions(Exclusions::new([key("top")].into(), []).unwrap());
        let database = ctx.index_dir.join(DATABASE);
        let stored = || {
            let db = Connection::open(&database).unwrap();
            let mut rows = db.prepare("SELECT id FROM sessions ORDER BY id").unwrap();
            rows.query_map([], |row| row.get::<_, String>(0))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap()
        };
        let holds_secret = || {
            let marker = b"family secret";
            fs::read(&database)
                .unwrap()
                .windows(marker.len())
                .any(|bytes| bytes == marker)
        };
        let build = || {
            let stats = refresh(&ctx, &agents, &RefreshOptions::FULL)
                .unwrap()
                .data
                .unwrap();
            assert_eq!(stats.discovered, 3 + u64::from(include_parent));
            assert!(holds_secret());
        };
        build();
        let forgotten = forget(
            &listing,
            &ForgetOptions {
                wait: Duration::from_secs(5),
                observer: None,
            },
        )
        .unwrap()
        .data
        .unwrap();
        assert_eq!(forgotten.removed, 2 + u64::from(include_parent));
        assert_eq!(forgotten.unmatched, Vec::<String>::new());
        assert_eq!(stored(), ["visible"]);
        assert!(!holds_secret());

        let mut waiting = IndexSession::open(&listing).unwrap();
        build();
        let writer = fs::File::open(ctx.index_dir.join("writer.lock")).unwrap();
        writer.try_lock().unwrap();
        let options = RefreshOptions {
            wait: Duration::ZERO,
            ..RefreshOptions::QUERY
        };
        assert!(waiting.refresh(&agents, &options).unwrap().incomplete);
        let mut visible = Vec::new();
        waiting
            .visit_sessions(&mut |session| {
                visible.push(session.key.id);
                Ok(())
            })
            .unwrap();
        assert_eq!(visible, Vec::<String>::new());
        for id in ["child", "grandchild"] {
            assert_eq!(waiting.session(&key(id)).unwrap(), None);
            waiting
                .visit_entries(&key(id), &mut |_| panic!("returned a listed descendant"))
                .unwrap();
        }
        drop(writer);
        drop(waiting);

        let result = tail(
            &listing,
            &key("visible"),
            &TailOptions {
                max_entries: 1,
                kinds: BTreeSet::new(),
            },
        )
        .unwrap();
        assert_eq!(texts(&result.data.unwrap().entries), ["available"]);
        assert_eq!(stored(), ["visible"]);
    }
}

#[test]
fn a_stale_read_checks_stored_parents_even_under_the_same_list() {
    let dir = tempfile::tempdir().unwrap();
    let ctx =
        context(dir.path()).with_exclusions(Exclusions::new([key("top")].into(), []).unwrap());
    let summaries = support::antigravity_summary(&ctx);
    for id in ["child", "visible"] {
        summary(&summaries, id, 1, "", None);
        Native::user(0, id).insert(&database(&ctx, id));
    }
    let agents = BTreeSet::from([AGENT]);
    refresh(&ctx, &agents, &RefreshOptions::FULL).unwrap();
    let mut waiting = IndexSession::open(&ctx).unwrap();
    let writer = fs::File::open(ctx.index_dir.join("writer.lock")).unwrap();
    writer.try_lock().unwrap();
    let db = Connection::open(ctx.index_dir.join(DATABASE)).unwrap();
    db.execute(
        "UPDATE sessions SET metadata=json_set(metadata,'$.parent',json(?1)) WHERE id='child'",
        [serde_json::to_string(&key("top")).unwrap()],
    )
    .unwrap();
    drop(db);
    let options = RefreshOptions {
        wait: Duration::ZERO,
        ..RefreshOptions::QUERY
    };
    assert!(waiting.refresh(&agents, &options).unwrap().incomplete);
    let mut visible = Vec::new();
    waiting
        .visit_sessions(&mut |session| {
            visible.push(session.key.id);
            Ok(())
        })
        .unwrap();
    assert_eq!(visible, ["visible"]);
    assert_eq!(waiting.session(&key("child")).unwrap(), None);
    waiting
        .visit_entries(&key("child"), &mut |_| {
            panic!("returned a listed descendant")
        })
        .unwrap();
}

#[test]
fn antigravity_parent_links_stay_within_their_index_namespace() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    add_family(&ctx, true, false);
    let mut other = context(&dir.path().join("other"));
    other.index_dir.clone_from(&ctx.index_dir);
    let summaries = support::antigravity_summary(&other);
    summary(&summaries, "child", 1, "", Some("independent"));
    Native::user(0, "other namespace").insert(&database(&other, "child"));
    let agents = BTreeSet::from([AGENT]);
    for store in [&ctx, &other] {
        refresh(store, &agents, &RefreshOptions::FULL).unwrap();
    }
    let listing = ctx.with_exclusions(Exclusions::new([key("top")].into(), []).unwrap());
    let forgotten = forget(
        &listing,
        &ForgetOptions {
            wait: Duration::from_secs(5),
            observer: None,
        },
    )
    .unwrap()
    .data
    .unwrap();
    assert_eq!(forgotten.removed, 2);
    let stats = refresh(&other, &agents, &RefreshOptions::FULL)
        .unwrap()
        .data
        .unwrap();
    assert_eq!(stats.reused, 1);
    let mut kept = Vec::new();
    entries(
        &other,
        &key("child"),
        &RefreshOptions::QUERY,
        &mut |entry| {
            kept.push(entry.text);
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(kept, ["other namespace"]);
}

#[test]
fn incomplete_antigravity_discovery_with_a_list_withholds_unseen_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let summaries = support::antigravity_summary(&ctx);
    summary(&summaries, "child", 1, "", None);
    summary(&summaries, "visible", 1, "", None);
    Native::user(0, "available").insert(&database(&ctx, "visible"));
    let db = database(&ctx, "child");
    Native::user(0, "family secret").insert(&db);
    let listing = ctx
        .clone()
        .with_exclusions(Exclusions::new([key("top")].into(), []).unwrap());
    let stats = refresh(&listing, &BTreeSet::from([AGENT]), &RefreshOptions::FULL)
        .unwrap()
        .data
        .unwrap();
    assert_eq!(stats.reparsed, 2);
    db.execute(
        "INSERT INTO trajectory_metadata_blob VALUES('main',?)",
        [bytes(5, "top")],
    )
    .unwrap();
    drop(db);
    fs::write(
        ctx.roots.antigravity_data.join("conversations/broken.db"),
        "unreadable",
    )
    .unwrap();

    let gated = RefreshOptions {
        build: BuildPolicy::Limit {
            max_ms: 0,
            admission: Admission::PerAgent,
        },
        ..RefreshOptions::QUERY
    };
    let deferred = sessions(&listing, &filter(), &gated).unwrap();
    assert!(deferred.incomplete);
    let deferred_ids: Vec<_> = deferred
        .data
        .unwrap()
        .into_iter()
        .map(|session| session.key.id)
        .collect();
    assert_eq!(deferred_ids, ["visible"]);

    let mut emitted = Vec::new();
    let result = entries(
        &listing,
        &key("child"),
        &RefreshOptions::QUERY,
        &mut |entry| {
            emitted.push(entry.text);
            Ok(())
        },
    )
    .unwrap();
    assert!(result.incomplete);
    assert_eq!(result.data, None);
    assert_eq!(emitted, Vec::<String>::new());
    let hits = search(
        &listing,
        &support::search_options("family secret", filter()),
        &RefreshOptions::QUERY,
    )
    .unwrap();
    assert!(hits.incomplete);
    assert_eq!(hits.data.unwrap().count, 0);
    let selected = sessions(&listing, &filter(), &RefreshOptions::QUERY).unwrap();
    assert!(selected.incomplete);
    let ids: Vec<_> = selected
        .data
        .unwrap()
        .into_iter()
        .map(|session| session.key.id)
        .collect();
    assert_eq!(ids, ["broken", "visible"]);
}

#[test]
fn antigravity_workspace_falls_back_to_native_uri_and_exact_history_identity() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let summaries = support::antigravity_summary(&ctx);
    summary(&summaries, "native", 1, "", None);
    let db = database(&ctx, "native");
    Native::user(0, "native workspace").insert(&db);
    let blob = bytes(1, bytes(1, "file:///fixture/a%20space"));
    db.execute(
        "INSERT INTO trajectory_metadata_blob VALUES('main',?)",
        [blob],
    )
    .unwrap();
    support::antigravity_legacy(&ctx, &summaries, "legacy", "history workspace");
    summaries
        .execute(
            "UPDATE conversation_summaries SET workspace_uris='' WHERE conversation_id='legacy'",
            [],
        )
        .unwrap();
    fs::write(ctx.roots.antigravity_data.join("history.jsonl"), json!({"conversationId":"legacy","workspace":"/fixture/history path","display":"synthetic recall"}).to_string()+"\n").unwrap();
    assert_eq!(
        direct(&ctx, "native").0.session.cwd.as_deref(),
        Some(Path::new("/fixture/a space"))
    );
    assert_eq!(
        direct(&ctx, "legacy").0.session.cwd.as_deref(),
        Some(Path::new("/fixture/history path"))
    );
}

#[test]
fn antigravity_native_resume_reparses_only_changed_source_and_keeps_stable_prefix() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let summaries = support::antigravity_summary(&ctx);
    for id in ["one", "two"] {
        summary(&summaries, id, 1, "", None);
        Native::user(0, "original prompt").insert(&database(&ctx, id));
    }
    let selected = BTreeSet::from([AGENT]);
    assert!(
        !refresh(&ctx, &selected, &RefreshOptions::QUERY)
            .unwrap()
            .incomplete
    );
    let db = Connection::open(ctx.roots.antigravity_data.join("conversations/one.db")).unwrap();
    Native::assistant(1, "resumed answer").insert(&db);
    summaries
        .execute(
            "UPDATE conversation_summaries SET step_count=2 WHERE conversation_id='one'",
            [],
        )
        .unwrap();
    let changed = refresh(&ctx, &selected, &RefreshOptions::QUERY).unwrap();
    assert!(!changed.incomplete, "{:?}", changed.diagnostics);
    let stats = changed.data.unwrap();
    assert_eq!((stats.reparsed, stats.reused), (1, 1));
    let mut result = Vec::new();
    entries(&ctx, &key("one"), &RefreshOptions::QUERY, &mut |entry| {
        result.push(entry);
        Ok(())
    })
    .unwrap();
    assert_eq!(texts(&result), ["original prompt", "resumed answer"]);
    assert_eq!(result[0].source_id, "step:0:0");
    logs(
        &ctx,
        "one",
        "transcript_full.jsonl",
        &[json_step(1, "PLANNER_RESPONSE", "MODEL", "resumed answer")],
    );
    db.execute("DELETE FROM steps WHERE idx=1", []).unwrap();
    summaries
        .execute(
            "UPDATE conversation_summaries SET step_count=1 WHERE conversation_id='one'",
            [],
        )
        .unwrap();
    let hits = search(
        &ctx,
        &support::search_options("resumed answer", filter()),
        &RefreshOptions::QUERY,
    )
    .unwrap();
    assert!(!hits.incomplete);
    assert_eq!(hits.data.unwrap().count, 0);
    let changed = refresh(&ctx, &selected, &RefreshOptions::QUERY)
        .unwrap()
        .data
        .unwrap();
    assert_eq!((changed.reparsed, changed.reused), (1, 1));
    assert_eq!(texts(&direct(&ctx, "one").1), ["original prompt"]);
}

#[test]
fn antigravity_malformed_native_steps_keep_other_entries_and_report_incomplete() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let summaries = support::antigravity_summary(&ctx);
    summary(&summaries, "partial", 3, "", None);
    let db = database(&ctx, "partial");
    Native::user(0, "retained prompt").insert(&db);
    db.execute(
        "INSERT INTO steps(idx,step_type,status,step_payload,step_format) VALUES(1,15,3,?,0)",
        [b"\xff".as_slice()],
    )
    .unwrap();
    Native::new(2, 14, 19, number(2, 42)).insert(&db);
    let (parsed, entries) = direct(&ctx, "partial");
    assert!(!parsed.complete);
    assert_eq!(texts(&entries), ["retained prompt"]);
    assert_eq!(parsed.diagnostics[0].code, "malformed_records");
    assert!(parsed.diagnostics[0].message.contains("2 malformed"));
}

#[test]
fn antigravity_native_store_is_protected_and_tail_reads_wal_without_changing_sources() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let summaries = support::antigravity_summary(&ctx);
    summaries
        .execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0")
        .unwrap();
    summary(&summaries, "live", 1, "", None);
    let db = database(&ctx, "live");
    db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0")
        .unwrap();
    Native::user(0, "WAL prompt").insert(&db);
    let dir = ctx.roots.antigravity_data.join("conversations");
    let summary_files = || {
        fs::read_dir(&ctx.roots.antigravity_data)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.is_file())
    };
    let files = fs::read_dir(&dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .chain(summary_files())
        .collect::<BTreeSet<_>>();
    let before = files
        .iter()
        .map(|path| fs::read(path).unwrap())
        .collect::<Vec<_>>();
    let result = tail(
        &ctx,
        &key("live"),
        &TailOptions {
            max_entries: 1,
            kinds: BTreeSet::new(),
        },
    )
    .unwrap();
    assert!(!result.incomplete, "{:?}", result.diagnostics);
    assert_eq!(texts(&result.data.unwrap().entries), ["WAL prompt"]);
    assert_eq!(
        files,
        fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .chain(summary_files())
            .collect()
    );
    assert_eq!(
        before,
        files
            .iter()
            .map(|path| fs::read(path).unwrap())
            .collect::<Vec<_>>()
    );
    let mut overlap = ctx.clone();
    overlap.index_dir = ctx.roots.antigravity_data.join("index");
    assert!(IndexSession::open(&overlap).is_err());
    assert!(!overlap.index_dir.exists());
    let scratch = ctx.roots.antigravity_data.join("scratch");
    let overlap = ctx.with_scratch_dir(scratch.clone());
    assert!(
        tail(
            &overlap,
            &key("live"),
            &TailOptions {
                max_entries: 1,
                kinds: BTreeSet::new()
            }
        )
        .is_err()
    );
    assert!(!scratch.exists());
}

#[test]
fn antigravity_compact_search_limits_native_tool_results_and_full_reads_keep_the_text() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let summaries = support::antigravity_summary(&ctx);
    summary(&summaries, "tool", 1, "", None);
    let result = format!("tool-output-front {} tool-output-end", "x".repeat(5000));
    Native {
        tool: Some("read_file"),
        ..Native::new(0, 132, 140, bytes(2, bytes(1, &result)))
    }
    .insert(&database(&ctx, "tool"));
    let (parsed, entries) = direct(&ctx, "tool");
    assert!(parsed.complete);
    assert_eq!(entries[0].searchable, Searchable::ToolResult);
    assert_eq!(entries[0].text, result);
    let find = |ctx: &Context, query| {
        search(
            ctx,
            &support::search_options(query, filter()),
            &RefreshOptions::QUERY,
        )
        .unwrap()
        .data
        .unwrap()
        .count
    };
    assert_eq!(find(&ctx, "tool-output-end"), 1);
    assert_eq!(find(&ctx, "tool-output-front"), 0);
    let mut full = ctx.with_coverage(Coverage::Full, true);
    full.index_dir = dir.path().join("full-index");
    assert_eq!(find(&full, "tool-output-front"), 1);
}

#[test]
fn antigravity_missing_store_is_empty_and_malformed_legacy_records_are_incomplete() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let missing = sessions(&ctx, &filter(), &RefreshOptions::QUERY).unwrap();
    assert!(!missing.incomplete, "{:?}", missing.diagnostics);
    assert_eq!(missing.diagnostics, [] as [slimetrail::Diagnostic; 0]);
    assert_eq!(missing.data.unwrap(), [] as [slimetrail::Session; 0]);
    let summaries = support::antigravity_summary(&ctx);
    support::antigravity_legacy(&ctx, &summaries, "old", "retained text");
    let path = ctx
        .roots
        .antigravity_data
        .join("brain/old/.system_generated/logs/transcript_full.jsonl");
    let text = fs::read_to_string(&path).unwrap();
    fs::write(&path, format!("{text}malformed native line\n")).unwrap();
    let (parsed, entries) = direct(&ctx, "old");
    assert!(!parsed.complete);
    assert_eq!(parsed.diagnostics[0].code, "malformed_records");
    assert_eq!(texts(&entries), ["retained text"]);
}

#[test]
fn antigravity_locate_ignores_an_unrelated_damaged_conversation() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let summaries = support::antigravity_summary(&ctx);
    support::antigravity_legacy(&ctx, &summaries, "good", "target prompt");
    fs::write(
        ctx.roots.antigravity_data.join("conversations/broken.db"),
        "invalid SQLite database",
    )
    .unwrap();
    let result = tail(
        &ctx,
        &key("good"),
        &TailOptions {
            max_entries: 1,
            kinds: BTreeSet::new(),
        },
    )
    .unwrap();
    assert!(!result.incomplete, "{:?}", result.diagnostics);
    assert_eq!(texts(&result.data.unwrap().entries), ["target prompt"]);
}

#[test]
fn antigravity_malformed_summary_preserves_healthy_sibling_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let db = support::antigravity_summary(&ctx);
    summary(&db, "parent", 0, r#"["file:///fixture/project"]"#, None);
    summary(&db, "child", 1, "", Some("parent"));
    summary(&db, "broken", 1, r#"["file:///fixture/project%ZZ"]"#, None);
    Native::user(0, "child prompt").insert(&database(&ctx, "child"));
    Native::user(0, "retained prompt").insert(&database(&ctx, "broken"));
    let result = sessions(&ctx, &filter(), &RefreshOptions::QUERY).unwrap();
    assert!(result.incomplete);
    let sessions = result.data.unwrap();
    assert_eq!(sessions.len(), 3);
    let child = sessions
        .iter()
        .find(|session| session.key == key("child"))
        .unwrap();
    assert_eq!(child.parent, Some(key("parent")));
    assert_eq!(child.cwd.as_deref(), Some(Path::new("/fixture/project")));
    let (parent, entries) = direct(&ctx, "parent");
    assert!(parent.complete);
    assert_eq!(entries, [] as [Entry; 0]);
    let (broken, entries) = direct(&ctx, "broken");
    assert!(!broken.complete);
    assert_eq!(broken.session.title.as_deref(), Some("Native title"));
    assert_eq!(texts(&entries), ["retained prompt"]);
}

#[test]
fn antigravity_fractional_timestamps_exclude_stale_context_for_identical_prompts() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let summaries = support::antigravity_summary(&ctx);
    summary(&summaries, "rewind", 1, "", None);
    Native::user(0, "same prompt").insert(&database(&ctx, "rewind"));
    let mut latest = json_step(
        0,
        "USER_INPUT",
        "USER_EXPLICIT",
        "<USER_REQUEST>same prompt</USER_REQUEST><ADDITIONAL_METADATA>current context</ADDITIONAL_METADATA>",
    );
    latest["created_at"] = json!(stamp(0).replace('Z', ".123Z"));
    let mut stale = json_step(
        0,
        "USER_INPUT",
        "USER_EXPLICIT",
        "<USER_REQUEST>same prompt</USER_REQUEST><ADDITIONAL_METADATA>stale context</ADDITIONAL_METADATA>",
    );
    stale["created_at"] = json!(stamp(0).replace('Z', ".456Z"));
    logs(&ctx, "rewind", "transcript_full.jsonl", &[latest, stale]);
    let (parsed, entries) = direct(&ctx, "rewind");
    assert!(parsed.complete, "{:?}", parsed.diagnostics);
    assert_eq!(texts(&entries), ["same prompt", "current context"]);
}

#[test]
fn antigravity_conflicting_legacy_versions_are_reported() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let summaries = support::antigravity_summary(&ctx);
    support::antigravity_legacy(&ctx, &summaries, "legacy", "full prompt");
    let mut compact = json_step(0, "USER_INPUT", "USER_EXPLICIT", "different compact prompt");
    compact["truncated_fields"] = json!(["content"]);
    logs(&ctx, "legacy", "transcript.jsonl", &[compact]);
    let (parsed, entries) = direct(&ctx, "legacy");
    assert!(!parsed.complete);
    assert_eq!(parsed.diagnostics[0].code, "unsupported_transcript");
    assert_eq!(texts(&entries), ["full prompt"]);
}

#[test]
fn antigravity_literal_request_tags_and_ambiguous_context() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let summaries = support::antigravity_summary(&ctx);
    let prompt = "Explain <USER_REQUEST>example</USER_REQUEST> syntax.";
    summary(&summaries, "literal", 1, "", None);
    Native::user(0, prompt).insert(&database(&ctx, "literal"));
    let (parsed, entries) = direct(&ctx, "literal");
    assert!(parsed.complete);
    assert_eq!(texts(&entries), [prompt]);
    let wrapped = |context: &str| {
        json_step(
            0,
            "USER_INPUT",
            "USER_EXPLICIT",
            &format!(
                "<USER_REQUEST>{prompt}</USER_REQUEST><ADDITIONAL_METADATA>{context}</ADDITIONAL_METADATA>"
            ),
        )
    };
    logs(
        &ctx,
        "literal",
        "transcript_full.jsonl",
        &[wrapped("known context")],
    );
    let compact = logs(
        &ctx,
        "literal",
        "transcript.jsonl",
        &[wrapped("known context")],
    );
    let (parsed, entries) = direct(&ctx, "literal");
    assert!(parsed.complete);
    assert_eq!(texts(&entries), [prompt, "known context"]);
    assert!(entries[1].automated);
    logs(
        &ctx,
        "literal",
        "transcript_full.jsonl",
        &[wrapped("known context"), wrapped("stale context")],
    );
    let (parsed, entries) = direct(&ctx, "literal");
    assert!(!parsed.complete);
    assert_eq!(texts(&entries), [prompt]);
    assert_eq!(parsed.diagnostics[0].code, "unsupported_transcript");
    fs::remove_file(compact).unwrap();
    logs(
        &ctx,
        "literal",
        "transcript_full.jsonl",
        &[wrapped("stale context")],
    );
    let (parsed, entries) = direct(&ctx, "literal");
    assert!(!parsed.complete);
    assert_eq!(texts(&entries), [prompt]);
}

#[test]
fn antigravity_conflicting_tool_versions_keep_native_output_and_error() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let summaries = support::antigravity_summary(&ctx);
    summary(&summaries, "tool", 1, "", None);
    let db = database(&ctx, "tool");
    Native {
        status: 7,
        tool: Some("read_file"),
        ..Native::new(0, 8, 14, bytes(4, "native file content"))
    }
    .insert(&db);
    db.execute(
        "UPDATE steps SET error_details=? WHERE idx=0",
        [bytes(2, "native permission error")],
    )
    .unwrap();
    let mut stale = json_step(
        0,
        "VIEW_FILE",
        "MODEL",
        "discarded output native file content",
    );
    stale["status"] = json!("ERROR");
    stale["error"] = json!("discarded error");
    let mut current = json_step(0, "VIEW_FILE", "MODEL", "native file content");
    current["status"] = json!("ERROR");
    logs(&ctx, "tool", "transcript_full.jsonl", &[current, stale]);
    let (parsed, entries) = direct(&ctx, "tool");
    assert!(parsed.complete);
    assert_eq!(
        texts(&entries),
        ["native file content\nnative permission error"]
    );
    assert_eq!(entries[0].tool_name.as_deref(), Some("read_file"));
    summary(&summaries, "view", 1, "", None);
    Native::new(0, 8, 14, bytes(4, "needle")).insert(&database(&ctx, "view"));
    logs(
        &ctx,
        "view",
        "transcript_full.jsonl",
        &[json_step(
            0,
            "VIEW_FILE",
            "MODEL",
            "discarded output needle",
        )],
    );
    let (parsed, entries) = direct(&ctx, "view");
    assert!(parsed.complete);
    assert_eq!(texts(&entries), ["needle"]);
}

#[test]
fn antigravity_native_only_step_types_keep_text_and_failures() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let summaries = support::antigravity_summary(&ctx);
    let db = database(&ctx, "native-types");
    let cases = [
        (
            7,
            13,
            bytes(4, [bytes(1, "src/file"), bytes(3, "grep match")].concat()),
        ),
        (
            8,
            14,
            [bytes(1, "file path"), bytes(4, "file contents")].concat(),
        ),
        (
            9,
            15,
            [bytes(1, "folder"), bytes(3, bytes(1, "child"))].concat(),
        ),
        (17, 24, bytes(3, bytes(9, "step error"))),
        (
            21,
            28,
            [
                bytes(2, "echo command"),
                bytes(21, bytes(1, "command output")),
            ]
            .concat(),
        ),
        (33, 42, bytes(5, "web result")),
        (90, 103, bytes(1, "ephemeral notice")),
        (98, 111, Vec::new()),
        (101, 114, bytes(2, bytes(2, "system notice"))),
        (
            138,
            154,
            bytes(
                1,
                [bytes(1, "Question?"), bytes(2, bytes(1, "Choice"))].concat(),
            ),
        ),
    ];
    for (index, (kind, field, body)) in cases.into_iter().enumerate() {
        Native::new(index as u64, kind, field, body).insert(&db);
    }
    Native {
        status: 7,
        ..Native::new(10, 15, 20, Vec::new())
    }
    .insert(&db);
    db.execute(
        "UPDATE steps SET error_details=? WHERE idx=10",
        [bytes(2, "planner failed")],
    )
    .unwrap();
    Native {
        status: 6,
        tool: Some("run_command"),
        ..Native::new(11, 132, 140, Vec::new())
    }
    .insert(&db);
    Native {
        status: 7,
        ..Native::new(12, 28, 37, Vec::new())
    }
    .insert(&db);
    db.execute(
        "UPDATE steps SET error_details=? WHERE idx=12",
        [bytes(2, "tool failed")],
    )
    .unwrap();
    summary(&summaries, "native-types", 13, "", None);
    let (parsed, entries) = direct(&ctx, "native-types");
    assert!(parsed.complete, "{:?}", parsed.diagnostics);
    assert_eq!(
        texts(&entries),
        [
            "src/file\ngrep match",
            "file path\nfile contents",
            "folder\nchild",
            "step error",
            "echo command\ncommand output",
            "web result",
            "ephemeral notice",
            "system notice",
            "Question?\nChoice",
            "planner failed",
            "CANCELED",
            "tool failed"
        ]
    );
    assert_eq!(entries[4].searchable, Searchable::Text);
    assert_eq!(entries[0].tool_name.as_deref(), Some("grep_search"));
    assert_eq!(entries[2].tool_name.as_deref(), Some("list_dir"));
    assert_eq!(entries[9].subtype.as_deref(), Some("error"));
    assert_eq!(entries[11].tool_name, None);
}

#[test]
fn antigravity_summary_changes_and_history_recovery_reuse_healthy_sources() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let db = support::antigravity_summary(&ctx);
    for id in ["one", "two"] {
        support::antigravity_legacy(&ctx, &db, id, "prompt");
    }
    let agents = BTreeSet::from([AGENT]);
    assert!(
        !refresh(&ctx, &agents, &RefreshOptions::QUERY)
            .unwrap()
            .incomplete
    );
    db.execute(
        "UPDATE conversation_summaries SET title='Summary rename' WHERE conversation_id='one'",
        [],
    )
    .unwrap();
    let changed = refresh(&ctx, &agents, &RefreshOptions::QUERY)
        .unwrap()
        .data
        .unwrap();
    assert_eq!((changed.reparsed, changed.reused), (1, 1));
    assert_eq!(
        direct(&ctx, "one").0.session.title.as_deref(),
        Some("Summary rename")
    );
    let history = ctx.roots.antigravity_data.join("history.jsonl");
    fs::write(&history, "malformed history\n").unwrap();
    db.execute(
        "DELETE FROM conversation_summaries WHERE conversation_id='two'",
        [],
    )
    .unwrap();
    fs::remove_file(ctx.roots.antigravity_data.join("conversations/two.pb")).unwrap();
    fs::remove_dir_all(ctx.roots.antigravity_data.join("brain/two")).unwrap();
    let partial = refresh(&ctx, &agents, &RefreshOptions::QUERY).unwrap();
    assert!(partial.incomplete);
    let stats = partial.data.unwrap();
    assert_eq!((stats.reparsed, stats.reused, stats.removed), (0, 1, 1));
    fs::write(&history, "").unwrap();
    let recovered = refresh(&ctx, &agents, &RefreshOptions::QUERY).unwrap();
    assert!(!recovered.incomplete, "{:?}", recovered.diagnostics);
    assert_eq!(recovered.data.unwrap().reused, 1);
}

#[test]
fn antigravity_missing_inventory_and_native_count_mismatch_are_incomplete() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let summaries = support::antigravity_summary(&ctx);
    summary(&summaries, "gaps", 3, "", None);
    let db = database(&ctx, "gaps");
    Native::user(0, "first prompt").insert(&db);
    Native::assistant(2, "retained answer").insert(&db);
    let (parsed, entries) = direct(&ctx, "gaps");
    assert!(!parsed.complete);
    assert_eq!(texts(&entries), ["first prompt", "retained answer"]);
    drop(db);
    drop(summaries);
    fs::remove_file(ctx.roots.antigravity_data.join("conversation_summaries.db")).unwrap();
    fs::remove_file(ctx.roots.antigravity_data.join("conversations/gaps.db")).unwrap();
    let result = sessions(&ctx, &filter(), &RefreshOptions::QUERY).unwrap();
    assert!(result.incomplete);
    assert_eq!(result.diagnostics[0].code, "metadata_unavailable");
}

#[test]
fn antigravity_optional_damage_retains_native_text_and_names_affected_log() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let summaries = support::antigravity_summary(&ctx);
    summary(&summaries, "healthy", 1, "", None);
    Native::user(0, "native prompt").insert(&database(&ctx, "healthy"));
    let annotation = ctx.roots.antigravity_data.join("annotations/healthy.pbtxt");
    fs::create_dir_all(&annotation).unwrap();
    let compact = logs(&ctx, "healthy", "transcript.jsonl", &[]);
    fs::write(&compact, "invalid log\n").unwrap();
    let (parsed, entries) = direct(&ctx, "healthy");
    assert!(!parsed.complete);
    assert_eq!(texts(&entries), ["native prompt"]);
    assert!(
        parsed
            .diagnostics
            .iter()
            .any(|d| d.code == "malformed_records" && d.source.as_deref() == compact.to_str())
    );
    assert!(
        parsed
            .diagnostics
            .iter()
            .any(|d| d.code == "malformed_metadata" && d.source.as_deref() == annotation.to_str())
    );
    fs::remove_dir(&annotation).unwrap();
    fs::remove_file(compact).unwrap();
    fs::File::create(&annotation)
        .unwrap()
        .set_len(16 * 1024 * 1024 + 1)
        .unwrap();
    let (parsed, entries) = direct(&ctx, "healthy");
    assert!(!parsed.complete);
    assert_eq!(texts(&entries), ["native prompt"]);
    assert_eq!(parsed.diagnostics.len(), 1);
    assert_eq!(parsed.diagnostics[0].code, "malformed_metadata");
    assert_eq!(parsed.diagnostics[0].source.as_deref(), annotation.to_str());
}

#[test]
fn antigravity_secondary_transcript_change_rejects_mixed_parse() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let summaries = support::antigravity_summary(&ctx);
    support::antigravity_legacy(&ctx, &summaries, "legacy", "prompt");
    let compact = logs(
        &ctx,
        "legacy",
        "transcript.jsonl",
        &[json_step(
            0,
            "USER_INPUT",
            "USER_EXPLICIT",
            "<USER_REQUEST>prompt</USER_REQUEST>",
        )],
    );
    let source = source_for(&ctx.discovery(), AGENT).unwrap();
    let found = source.locate(&ctx.discovery(), &key("legacy")).unwrap();
    let result = source.parse(
        &found.sessions[0],
        &slugline::sources::ParseOptions::default(),
        None,
        &mut |_| {
            fs::write(&compact, "replacement\n").unwrap();
            Ok(())
        },
    );
    assert!(result.is_err());
    let (parsed, entries) = direct(&ctx, "legacy");
    assert!(!parsed.complete);
    assert_eq!(texts(&entries), ["prompt"]);
}

#[test]
fn antigravity_legacy_gaps_and_duplicate_versions_retain_available_steps() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let summaries = support::antigravity_summary(&ctx);
    let prompt = json_step(0, "USER_INPUT", "USER_EXPLICIT", "retained prompt");
    let answer = |index| json_step(index, "PLANNER_RESPONSE", "MODEL", "retained answer");
    let cases = [
        ("gap", 3, vec![prompt.clone(), answer(2)]),
        (
            "duplicate",
            2,
            vec![
                json_step(0, "USER_INPUT", "USER_EXPLICIT", "old prompt"),
                prompt.clone(),
                answer(1),
            ],
        ),
        (
            "suffix",
            2,
            vec![
                prompt,
                answer(1),
                json_step(2, "PLANNER_RESPONSE", "MODEL", "stale suffix"),
            ],
        ),
    ];
    for (id, count, records) in cases {
        summary(&summaries, id, count, "", None);
        logs(&ctx, id, "transcript_full.jsonl", &records);
        let result = tail(
            &ctx,
            &key(id),
            &TailOptions {
                max_entries: 5,
                kinds: BTreeSet::new(),
            },
        )
        .unwrap();
        assert!(result.incomplete, "{id}");
        assert_eq!(
            texts(&result.data.unwrap().entries),
            ["retained prompt", "retained answer"]
        );
    }
}

#[test]
fn antigravity_code_action_exports_and_damaged_native_steps() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let summaries = support::antigravity_summary(&ctx);
    summary(&summaries, "action", 2, "", None);
    let db = database(&ctx, "action");
    Native::new(
        0,
        5,
        10,
        bytes(1, bytes(1, bytes(4, bytes(6, bytes(2, "edited text"))))),
    )
    .insert(&db);
    Native::new(1, 5, 10, bytes(2, bytes(1, bytes(8, "replacement text")))).insert(&db);
    let (partial, entries) = direct(&ctx, "action");
    assert!(!partial.complete);
    assert_eq!(texts(&entries), ["edited text", "replacement text"]);
    logs(
        &ctx,
        "action",
        "transcript_full.jsonl",
        &[
            json_step(0, "CODE_ACTION", "MODEL", "edited text"),
            json_step(1, "CODE_ACTION", "MODEL", "replacement text"),
        ],
    );
    logs(
        &ctx,
        "action",
        "transcript.jsonl",
        &[
            json_step(0, "CODE_ACTION", "MODEL", "edited text"),
            json_step(1, "CODE_ACTION", "MODEL", "replacement text"),
        ],
    );
    let (parsed, entries) = direct(&ctx, "action");
    assert!(parsed.complete, "{:?}", parsed.diagnostics);
    assert_eq!(entries[0].kind, Kind::Tool);
    assert_eq!(texts(&entries), ["edited text", "replacement text"]);
    summary(&summaries, "view", 1, "", None);
    let view = database(&ctx, "view");
    view.execute_batch("DROP TABLE steps; CREATE VIEW steps AS SELECT 0 AS idx,14 AS step_type,3 AS status,X'00' AS step_payload").unwrap();
    let check_empty = |code: &str| {
        let result = tail(
            &ctx,
            &key("view"),
            &TailOptions {
                max_entries: 1,
                kinds: BTreeSet::new(),
            },
        )
        .unwrap();
        assert!(result.incomplete);
        assert_eq!(result.diagnostics.len(), 1);
        assert_eq!(result.diagnostics[0].code, code);
        let empty = result.data.unwrap();
        assert_eq!(empty.session.key, key("view"));
        assert_eq!(empty.entries, [] as [Entry; 0]);
    };
    check_empty("malformed_records");
    view.execute_batch("DROP VIEW steps").unwrap();
    check_empty("source_unavailable");
}

#[test]
fn antigravity_duplicate_fts_metadata_preserves_one_consistent_header() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let db = support::antigravity_summary(&ctx);
    summary(&db, "duplicate", 1, "", None);
    db.execute(
        "UPDATE conversation_summaries SET title='' WHERE conversation_id='duplicate'",
        [],
    )
    .unwrap();
    db.execute(
        "INSERT INTO conversations_fts VALUES('duplicate',-1,0,'Old title','/fixture/old')",
        [],
    )
    .unwrap();
    db.execute(
        "INSERT INTO conversations_fts VALUES('duplicate',-1,1,'New title','/fixture/new')",
        [],
    )
    .unwrap();
    Native::user(0, "retained prompt").insert(&database(&ctx, "duplicate"));
    let (parsed, entries) = direct(&ctx, "duplicate");
    assert!(!parsed.complete);
    assert_eq!(parsed.session.title.as_deref(), Some("New title"));
    assert_eq!(
        parsed.session.cwd.as_deref(),
        Some(Path::new("/fixture/new"))
    );
    assert!(parsed.session.archived);
    assert_eq!(texts(&entries), ["retained prompt"]);
}

#[test]
fn antigravity_unreadable_log_only_directory_is_an_inventory_failure() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let _summaries = support::antigravity_summary(&ctx);
    let folder = ctx.roots.antigravity_data.join("brain/log-only");
    fs::create_dir_all(&folder).unwrap();
    fs::write(folder.join(".system_generated"), "invalid directory").unwrap();
    let result = sessions(&ctx, &filter(), &RefreshOptions::QUERY).unwrap();
    assert!(result.incomplete);
    assert_eq!(
        result.diagnostics[0].source.as_deref(),
        folder.join(".system_generated").to_str()
    );
}

#[test]
fn antigravity_discovered_metadata_cannot_be_combined_with_a_later_rewrite() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let summaries = support::antigravity_summary(&ctx);
    summary(&summaries, "changed", 1, "", None);
    let db = database(&ctx, "changed");
    Native::user(0, "old prompt").insert(&db);
    let source = source_for(&ctx.discovery(), AGENT).unwrap();
    let found = source.locate(&ctx.discovery(), &key("changed")).unwrap();
    db.execute("DELETE FROM steps", []).unwrap();
    Native::user(0, "new prompt").insert(&db);
    let folder = ctx.roots.antigravity_data.join("annotations");
    fs::create_dir_all(&folder).unwrap();
    fs::write(folder.join("changed.pbtxt"), "title:\"New title\"").unwrap();
    let mut entries = Vec::new();
    assert!(
        source
            .parse(
                &found.sessions[0],
                &slugline::sources::ParseOptions::default(),
                None,
                &mut |entry| {
                    entries.push(entry);
                    Ok(())
                }
            )
            .is_err()
    );
    assert_eq!(entries, [] as [Entry; 0]);
    let (parsed, entries) = direct(&ctx, "changed");
    assert!(parsed.complete);
    assert_eq!(parsed.session.title.as_deref(), Some("New title"));
    assert_eq!(texts(&entries), ["new prompt"]);
}
