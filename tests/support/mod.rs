use rusqlite::{Connection, params};
use serde_json::{Value, json};
use slimetrail::{
    Agent, CaseMode, Context, Coverage, Entry, EntryFilter, Filter, Observer, QuerySet,
    RefreshEvent, Roots, SearchMode, SearchOptions, Session, SessionKey, Sort, TitleOrigin,
    index::{CachedSource, DATABASE, DiscoveryCache},
    resolve_roots,
    sources::{Discovery, ParseOptions, ParsedSession, RawSession, Source},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
};

pub(crate) fn discover(source: &dyn Source, ctx: &Context) -> Discovery {
    source
        .discover_with(&ctx.discovery(), Some(&DiscoveryCache::default()))
        .unwrap()
}

pub(crate) fn cached(discovery: &Discovery) -> DiscoveryCache {
    DiscoveryCache {
        by_source: discovery
            .sessions
            .iter()
            .map(|raw| {
                (
                    raw.source.clone(),
                    CachedSource {
                        key: raw.key.clone(),
                        dependencies: raw.dependencies.clone(),
                        fingerprint: raw.fingerprint.clone(),
                        state: None,
                    },
                )
            })
            .collect(),
        verify: false,
    }
}

pub(crate) fn parse(source: &dyn Source, raw: &RawSession) -> (ParsedSession, Vec<Entry>) {
    let mut entries = Vec::new();
    let parsed = source
        .parse(raw, &ParseOptions::default(), None, &mut |entry| {
            entries.push(entry);
            Ok(())
        })
        .unwrap();
    (parsed, entries)
}

fn env(base: &Path, codex_home: bool, data_home: bool) -> BTreeMap<String, String> {
    [
        (codex_home, "CODEX_HOME", "codex"),
        (data_home, "XDG_DATA_HOME", "data"),
    ]
    .into_iter()
    .filter(|(set, _, _)| *set)
    .map(|(_, name, dir)| (name.into(), base.join(dir).to_string_lossy().into_owned()))
    .collect()
}

pub(crate) fn roots_at(base: &Path) -> Roots {
    resolve_roots(base, &env(base, true, true)).unwrap()
}

pub(crate) fn search_options(query: &str, filter: Filter) -> SearchOptions {
    SearchOptions {
        filter,
        entry_filter: EntryFilter::default(),
        with_locations: false,
        query: query.into(),
        patterns: QuerySet::default(),
        mode: SearchMode::Ranked,
        regex: false,
        case_mode: CaseMode::Insensitive,
        whole_word: false,
        sort: Sort::Score,
        max_results: 50,
        max_snippets: 3,
        context_chars: 8,
    }
}

pub(crate) fn antigravity_summary(ctx: &Context) -> Connection {
    antigravity_summary_at(&ctx.roots.antigravity_data)
}

pub(crate) fn antigravity_summary_at(root: &Path) -> Connection {
    fs::create_dir_all(root.join("conversations")).unwrap();
    let store = Connection::open(root.join("conversation_summaries.db")).unwrap();
    store
        .execute_batch(include_str!("../fixtures/antigravity-summary-schema.sql"))
        .unwrap();
    store
}

pub(crate) fn antigravity_legacy(ctx: &Context, store: &Connection, id: &str, text: &str) {
    antigravity_legacy_at(&ctx.roots.antigravity_data, store, id, text);
}

pub(crate) fn antigravity_legacy_at(root: &Path, store: &Connection, id: &str, text: &str) {
    fs::write(
        root.join("conversations").join(format!("{id}.pb")),
        "synthetic legacy data",
    )
    .unwrap();
    let logs = root.join("brain").join(id).join(".system_generated/logs");
    fs::create_dir_all(&logs).unwrap();
    fs::write(logs.join("transcript_full.jsonl"), json!({
        "step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE",
        "created_at":"2026-08-10T10:00:00Z","content":format!("<USER_REQUEST>{text}</USER_REQUEST>")
    }).to_string() + "\n").unwrap();
    store.execute("INSERT INTO conversation_summaries(conversation_id,title,step_count,last_modified_time,workspace_uris) VALUES(?, 'Antigravity title', 1, '2026-08-10 10:00:00+00:00', '[\"file:///fixture/project\"]')",[id]).unwrap();
}

pub(crate) fn proto_varint(mut value: u64) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let low = u8::try_from(value & 127).unwrap();
        value >>= 7;
        if value == 0 {
            out.push(low);
            return out;
        }
        out.push(low | 128);
    }
}

pub(crate) fn proto_number(field: u64, value: u64) -> Vec<u8> {
    [proto_varint(field << 3), proto_varint(value)].concat()
}

pub(crate) fn proto_bytes(field: u64, value: impl AsRef<[u8]>) -> Vec<u8> {
    let value = value.as_ref();
    [
        proto_varint(field << 3 | 2),
        proto_varint(value.len() as u64),
        value.to_vec(),
    ]
    .concat()
}

pub(crate) fn antigravity_native(
    ctx: &Context,
    summaries: &Connection,
    id: &str,
    text: &str,
    summary_parent: Option<&str>,
    trajectory_meta: Option<&[u8]>,
) -> PathBuf {
    summaries
        .execute(
            "INSERT INTO conversation_summaries(conversation_id,title,step_count,last_modified_time,workspace_uris,parent_conversation_id) VALUES(?, 'Native title', 1, '2026-08-10 10:00:00.123+00:00', '[\"file:///fixture/project\"]', ?)",
            params![id, summary_parent],
        )
        .unwrap();
    let conversations = ctx.roots.antigravity_data.join("conversations");
    fs::create_dir_all(&conversations).unwrap();
    let path = conversations.join(format!("{id}.db"));
    let db = Connection::open(&path).unwrap();
    db.execute_batch(include_str!("../fixtures/antigravity-steps-schema.sql"))
        .unwrap();
    let stamp = [proto_number(1, 1_786_356_000), proto_number(2, 0)].concat();
    let metadata = proto_bytes(1, stamp);
    let payload = [
        proto_number(1, 14),
        proto_number(4, 3),
        proto_bytes(5, &metadata),
        proto_bytes(19, proto_bytes(2, text)),
    ]
    .concat();
    db.execute(
        "INSERT INTO steps(idx,step_type,status,metadata,step_payload,step_format) VALUES(0,14,3,?,?,0)",
        params![metadata, payload],
    )
    .unwrap();
    if let Some(blob) = trajectory_meta {
        db.execute(
            "INSERT INTO trajectory_metadata_blob VALUES('main', ?)",
            [blob],
        )
        .unwrap();
    }
    path
}

pub(crate) fn opencode_store(ctx: &Context) -> Connection {
    let path = &ctx.roots.opencode_db;
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let store = Connection::open(path).unwrap();
    store
        .execute_batch(include_str!("../fixtures/opencode-schema.sql"))
        .unwrap();
    store
}

pub(crate) fn opencode_session(store: &Connection, id: &str, text: &str) {
    store
        .execute(
            "INSERT INTO session_v2(id,directory,path,title,time_created,time_updated) VALUES(?, '/fixture/project', '', 'OpenCode title', 1786356000000, 1786356300000)",
            [id],
        )
        .unwrap();
    let data = json!({"text": text, "time": {"created": 1_786_356_001_000_i64}});
    store
        .execute(
            "INSERT INTO session_message(id,session_id,type,seq,time_created,time_updated,data) VALUES(?, ?, 'user', 1, 1786356001000, 1786356001000, ?)",
            params![format!("{id}-m1"), id, data.to_string()],
        )
        .unwrap();
}

pub(crate) fn devin_store(ctx: &Context) -> Connection {
    let path = &ctx.roots.devin_sessions_db;
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let store = Connection::open(path).unwrap();
    store
        .execute_batch(include_str!("../fixtures/devin-schema.sql"))
        .unwrap();
    store
}

pub(crate) fn devin_session(store: &Connection, id: &str, text: &str) {
    store
        .execute(
            "INSERT INTO sessions VALUES(?, '/fixture/project', 'Devin title', 1786356000, 1786356300, 1, 0)",
            [id],
        )
        .unwrap();
    let chat = json!({"role":"user","content":text,"metadata":{"is_user_input":true,"telemetry":{"source":"user"}}});
    store
        .execute(
            "INSERT INTO message_nodes(session_id,node_id,parent_node_id,chat_message,created_at,metadata) VALUES(?,1,NULL,?,1786356060,'{}')",
            params![id, chat.to_string()],
        )
        .unwrap();
}

pub(crate) fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

pub(crate) fn lines(records: &[Value]) -> String {
    records
        .iter()
        .map(|record| record.to_string() + "\n")
        .collect()
}

pub(crate) fn claude(ctx: &Context, id: &str, text: &str) -> PathBuf {
    let path = ctx
        .roots
        .claude_projects
        .join(format!("app-{id}/{id}.jsonl"));
    let record = json!({"type":"user","sessionId":id,"uuid":"u1","cwd":"/fixture/project","timestamp":"2026-08-10T10:00:00Z","message":{"role":"user","content":text}});
    write(&path, &lines(&[record]));
    path
}

pub(crate) fn set_mtime(path: &Path, time: std::time::SystemTime) {
    let file = fs::File::options().write(true).open(path).unwrap();
    file.set_modified(time).unwrap();
}

/// The database that all Antigravity conversations share, created if it is missing.
pub(crate) fn summaries(ctx: &Context) -> Connection {
    let path = ctx.roots.antigravity_data.join("conversation_summaries.db");
    if path.exists() {
        Connection::open(path).unwrap()
    } else {
        antigravity_summary(ctx)
    }
}

pub(crate) struct Placed {
    pub(crate) files: Vec<PathBuf>,
    pub(crate) folder: PathBuf,
}

fn in_folder(file: PathBuf) -> Placed {
    let folder = file.parent().unwrap().to_owned();
    Placed {
        files: vec![file],
        folder,
    }
}

pub(crate) fn place(ctx: &Context, agent: Agent, id: &str, text: &str) -> Placed {
    let named = |root: &Path| root.join(format!("app-{id}/{id}.jsonl"));
    let stamp = "2026-08-10T10:00:00Z";
    match agent {
        Agent::Claude => in_folder(claude(ctx, id, text)),
        Agent::Codex => {
            let path = named(&ctx.roots.codex_sessions);
            write(
                &path,
                &lines(&[
                    json!({"type":"session_meta","timestamp":stamp,"payload":{"id":id,"cwd":"/fixture/project"}}),
                    json!({"type":"response_item","timestamp":stamp,"payload":{"type":"message","role":"user","content":text}}),
                ]),
            );
            in_folder(path)
        }
        Agent::Droid => {
            let path = named(&ctx.roots.droid_sessions);
            write(
                &path,
                &lines(&[
                    json!({"type":"session_start","id":id,"title":"Droid title","cwd":"/fixture/project"}),
                    json!({"type":"message","id":"m1","timestamp":stamp,"message":{"role":"user","content":[{"type":"text","text":text}]}}),
                ]),
            );
            in_folder(path)
        }
        Agent::Pi => {
            let path = named(&ctx.roots.pi_sessions);
            write(
                &path,
                &lines(&[
                    json!({"type":"session","id":id,"cwd":"/fixture/project","timestamp":stamp}),
                    json!({"type":"message","id":"m1","timestamp":stamp,"message":{"role":"user","content":text}}),
                ]),
            );
            in_folder(path)
        }
        Agent::Cursor => {
            let folder = ctx.roots.cursor_projects.join(format!("app-{id}"));
            let path = folder.join(format!("agent-transcripts/{id}/{id}.jsonl"));
            write(
                &path,
                &lines(&[
                    json!({"role":"user","message":{"content":[{"type":"text","text":text}]}}),
                ]),
            );
            let meta = ctx.roots.cursor_chats.join(format!("hash/{id}/meta.json"));
            write(&meta, &json!({"cwd":"/fixture/project","title":"Cursor title","createdAtMs":1_786_356_000_000_i64,"updatedAtMs":1_786_356_000_000_i64}).to_string());
            Placed {
                files: vec![path, meta],
                folder,
            }
        }
        Agent::Antigravity => {
            let root = &ctx.roots.antigravity_data;
            let store = summaries(ctx);
            antigravity_legacy(ctx, &store, id, text);
            let folder = root.join("brain").join(id);
            Placed {
                files: vec![
                    folder.join(".system_generated/logs/transcript_full.jsonl"),
                    root.join(format!("conversations/{id}.pb")),
                ],
                folder,
            }
        }
        Agent::Devin => {
            let path = &ctx.roots.devin_sessions_db;
            let store = if path.exists() {
                Connection::open(path).unwrap()
            } else {
                devin_store(ctx)
            };
            devin_session(&store, id, text);
            in_folder(path.clone())
        }
        Agent::Opencode => {
            let path = &ctx.roots.opencode_db;
            let store = if path.exists() {
                Connection::open(path).unwrap()
            } else {
                opencode_store(ctx)
            };
            opencode_session(&store, id, text);
            in_folder(path.clone())
        }
        _ => panic!("missing agent fixture"),
    }
}

pub(crate) struct ContextBuilder {
    base: PathBuf,
    codex_home: bool,
    data_home: bool,
    cwd: PathBuf,
    now_ms: i64,
    coverage: Coverage,
}

pub(crate) fn context_at(base: &Path) -> ContextBuilder {
    ContextBuilder {
        base: base.into(),
        codex_home: true,
        data_home: true,
        cwd: "/fixture/project".into(),
        now_ms: 0,
        coverage: Coverage::Compact,
    }
}

pub(crate) fn context(base: &Path) -> Context {
    context_at(base).build()
}

impl ContextBuilder {
    pub(crate) fn without_codex_home(self) -> Self {
        Self {
            codex_home: false,
            ..self
        }
    }

    pub(crate) fn without_data_home(self) -> Self {
        Self {
            data_home: false,
            ..self
        }
    }

    pub(crate) fn cwd(self, cwd: &Path) -> Self {
        Self {
            cwd: cwd.into(),
            ..self
        }
    }

    pub(crate) fn now_ms(self, now_ms: i64) -> Self {
        Self { now_ms, ..self }
    }

    pub(crate) fn coverage(self, coverage: Coverage) -> Self {
        Self { coverage, ..self }
    }

    pub(crate) fn build(self) -> Context {
        Context::new(
            resolve_roots(
                &self.base,
                &env(&self.base, self.codex_home, self.data_home),
            )
            .unwrap(),
            self.base.join("index"),
            self.cwd,
            self.now_ms,
            "UTC".into(),
        )
        .with_coverage(self.coverage, false)
        .with_scratch_dir(self.base.join("scratch"))
    }
}

pub(crate) fn an_hour_later(ctx: &Context, path: &Path) -> Context {
    let written = fs::metadata(path).unwrap();
    let mut later = ctx.clone();
    later.now_ms = written.mtime() * 1000 + written.mtime_nsec() / 1_000_000 + 3_600_000;
    later
}

pub(crate) fn session() -> Session {
    Session {
        key: "codex:synthetic".parse::<SessionKey>().unwrap(),
        title: Some("Synthetic session".into()),
        title_origin: Some(TitleOrigin::Native),
        source_updated_at: Some(1000),
        cwd: Some("/fixture/project".into()),
        branch: Some("main".into()),
        started_at: Some(0),
        updated_at: Some(1000),
        parent: None,
        source: "fixture.jsonl".into(),
        archived: false,
    }
}

fn files_below(directory: &Path) -> Vec<PathBuf> {
    fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .flat_map(|path| {
            if path.is_dir() {
                files_below(&path)
            } else {
                vec![path]
            }
        })
        .collect()
}

/// The checksums in the 136-byte header of a WAL index can equal a short marker by chance.
fn contents(path: &Path) -> Vec<u8> {
    let bytes = fs::read(path).unwrap();
    let header = if path.to_string_lossy().ends_with("-shm") {
        136
    } else {
        0
    };
    bytes.into_iter().skip(header).collect()
}

pub(crate) fn holding(directory: &Path, needle: &[u8]) -> Vec<PathBuf> {
    files_below(directory)
        .into_iter()
        .filter(|path| {
            contents(path)
                .windows(needle.len())
                .any(|window| window == needle)
        })
        .collect()
}

/// Makes the index claim that it was cleared for the list.
pub(crate) fn forge_record(listing: &Context) {
    let seq: i64 = Connection::open(listing.index_dir.join(DATABASE))
        .unwrap()
        .query_row("SELECT refresh_seq FROM settings", [], |row| row.get(0))
        .unwrap();
    let forged = json!({"refresh_seq": seq, "exclusions": listing.exclusions});
    let record = listing.index_dir.join("exclusions.json");
    fs::write(&record, forged.to_string()).unwrap();
    fs::set_permissions(&record, fs::Permissions::from_mode(0o600)).unwrap();
}

/// Records which agents a search wants refreshed and how often a run begins to clear the index.
#[derive(Default)]
pub(crate) struct RefreshSpy {
    asked: Mutex<BTreeSet<Agent>>,
    clearings: AtomicUsize,
}

impl RefreshSpy {
    pub(crate) fn asked(&self) -> BTreeSet<Agent> {
        self.asked.lock().unwrap().clone()
    }

    pub(crate) fn clearings(&self) -> usize {
        self.clearings.load(Relaxed)
    }
}

impl Observer for RefreshSpy {
    fn observe(&self, event: RefreshEvent) {
        if matches!(event, RefreshEvent::Clearing) {
            self.clearings.fetch_add(1, Relaxed);
        }
    }
    fn search_needs_refresh(&self, _: &Context, agents: &BTreeSet<Agent>) {
        self.asked.lock().unwrap().extend(agents);
    }
}
