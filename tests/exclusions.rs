#[allow(dead_code)]
mod support;
use rusqlite::{Connection, config::DbConfig, params};
use serde_json::{Value, json};
use slimetrail::{
    index::{DATABASE, IndexSession},
    *,
};
use std::{
    collections::BTreeSet,
    fs::{self, File},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    time::Duration,
};

const HIDDEN: &str = "held-0001";
const SHOWN: &str = "open-0002";
// The last character occurs nowhere else, so its bytes reveal text and full-text postings alike.
const MARKER: &str = "leakedword \u{2E0E}";
const RARE: &[u8] = "\u{2E0E}".as_bytes();
const WAIT: Duration = Duration::from_secs(5);

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn lines(records: &[Value]) -> String {
    records
        .iter()
        .map(|record| record.to_string() + "\n")
        .collect()
}

fn claude(ctx: &Context, id: &str, text: &str) -> PathBuf {
    let path = ctx
        .roots
        .claude_projects
        .join(format!("app-{id}/{id}.jsonl"));
    let record = json!({"type":"user","sessionId":id,"uuid":"u1","cwd":"/fixture/project","timestamp":"2026-08-10T10:00:00Z","message":{"role":"user","content":text}});
    write(&path, &lines(&[record]));
    path
}

struct Placed {
    files: Vec<PathBuf>,
    folder: PathBuf,
}

fn in_folder(file: PathBuf) -> Placed {
    let folder = file.parent().unwrap().to_owned();
    Placed {
        files: vec![file],
        folder,
    }
}

fn place(ctx: &Context, agent: Agent, id: &str, text: &str) -> Placed {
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
            let store = if root.exists() {
                Connection::open(root.join("conversation_summaries.db")).unwrap()
            } else {
                support::antigravity_summary(ctx)
            };
            support::antigravity_legacy(ctx, &store, id, text);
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
                support::devin_store(ctx)
            };
            support::devin_session(&store, id, text);
            in_folder(path.clone())
        }
        Agent::Opencode => {
            let path = &ctx.roots.opencode_db;
            let store = if path.exists() {
                Connection::open(path).unwrap()
            } else {
                support::opencode_store(ctx)
            };
            support::opencode_session(&store, id, text);
            in_folder(path.clone())
        }
        _ => panic!("missing agent fixture"),
    }
}

const fn shares_a_database(agent: Agent) -> bool {
    matches!(agent, Agent::Devin | Agent::Opencode)
}

struct Locked(PathBuf);
impl Locked {
    fn new(path: &Path) -> Self {
        fs::set_permissions(path, fs::Permissions::from_mode(0o000)).unwrap();
        Self(path.into())
    }
}
impl Drop for Locked {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700));
    }
}

fn trap(ctx: &Context, agent: Agent, way: Way, placed: &Placed) -> Vec<Locked> {
    match (agent, way) {
        (Agent::Devin, Way::Session) => {
            Connection::open(&ctx.roots.devin_sessions_db)
                .unwrap()
                .execute("UPDATE sessions SET main_chain_id=2 WHERE id=?", [HIDDEN])
                .unwrap();
            Connection::open(&ctx.roots.devin_sessions_db)
                .unwrap()
                .execute("INSERT INTO message_nodes(session_id,node_id,parent_node_id,chat_message,created_at) VALUES(?,2,1,?,1)", params![HIDDEN, format!("broken {MARKER}")])
                .unwrap();
            Vec::new()
        }
        (Agent::Opencode, Way::Session) => {
            Connection::open(&ctx.roots.opencode_db)
                .unwrap()
                .execute("INSERT INTO session_message(id,session_id,type,seq,time_created,time_updated,data) VALUES('broken',?,'user',2,1,1,?)", params![HIDDEN, format!("broken {MARKER}")])
                .unwrap();
            Vec::new()
        }
        (_, Way::Folder) => vec![Locked::new(&placed.folder)],
        _ => placed.files.iter().map(|path| Locked::new(path)).collect(),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Way {
    Session,
    File,
    Folder,
}

fn list(sessions: &[String], paths: &[&Path]) -> Exclusions {
    let list = json!({"version": 1, "sessions": sessions, "paths": paths});
    Exclusions::parse(list.to_string().as_bytes()).unwrap()
}

fn key(agent: Agent, id: &str) -> SessionKey {
    SessionKey {
        agent,
        id: id.into(),
    }
}

fn everywhere(agent: Agent) -> Filter {
    Filter {
        agents: BTreeSet::from([agent]),
        scope: Scope::All,
        cwd: "/fixture/project".into(),
        ..Filter::default()
    }
}

fn codes<T>(envelope: &Envelope<T>) -> Vec<&str> {
    envelope
        .diagnostics
        .iter()
        .map(|diagnostic| diagnostic.code.as_str())
        .collect()
}

fn mapped<T>(found: Envelope<T>, ids: impl FnOnce(T) -> Vec<String>) -> Envelope<Vec<String>> {
    Envelope {
        version: found.version,
        incomplete: found.incomplete,
        diagnostics: found.diagnostics,
        data: found.data.map(ids),
    }
}

fn hits(ctx: &Context, agent: Agent, query: &str) -> Envelope<Vec<String>> {
    let options = support::search_options(query, everywhere(agent));
    let found = search(ctx, &options, &RefreshOptions::QUERY).unwrap();
    mapped(found, |data| {
        data.results
            .into_iter()
            .map(|hit| hit.session.key.id)
            .collect()
    })
}

fn session_ids(ctx: &Context, agent: Agent) -> Envelope<Vec<String>> {
    let found = sessions(ctx, &everywhere(agent), &RefreshOptions::QUERY).unwrap();
    mapped(found, |data| {
        data.into_iter().map(|session| session.key.id).collect()
    })
}

fn index_all(ctx: &Context) -> Envelope<IndexStats> {
    refresh(ctx, &BTreeSet::new(), &RefreshOptions::FULL).unwrap()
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

fn holding(directory: &Path, needle: &[u8]) -> Vec<PathBuf> {
    files_below(directory)
        .into_iter()
        .filter(|path| {
            contents(path)
                .windows(needle.len())
                .any(|window| window == needle)
        })
        .collect()
}

fn check_every_command(ctx: &Context, agent: Agent, way: Way, control: &Context) {
    let context = format!("{agent} by {way:?}");
    let whole_store = shares_a_database(agent) && way != Way::Session;
    let expected: Vec<String> = if whole_store {
        Vec::new()
    } else {
        vec![SHOWN.into()]
    };
    let noted = ["sessions_excluded"];

    let unguarded = session_ids(control, agent);
    assert!(unguarded.incomplete, "{context}: the trap never fired");

    for state in ["live", "indexed"] {
        let context = format!("{context}, {state}");
        let hidden = hits(ctx, agent, "leakedword");
        assert_eq!(hidden.data.as_deref(), Some(&[][..]), "{context}");
        assert_eq!(codes(&hidden), noted, "{context}");
        assert!(!hidden.incomplete, "{context}");
        let shown = hits(ctx, agent, "harmless");
        assert_eq!(shown.data.as_ref(), Some(&expected), "{context}");
        assert_eq!(codes(&shown), noted, "{context}");
        if state == "live" {
            let indexed = refresh(ctx, &BTreeSet::from([agent]), &RefreshOptions::FULL).unwrap();
            assert_eq!(codes(&indexed), noted, "{context}");
            assert!(!indexed.incomplete, "{context}");
            let stats = indexed.data.unwrap();
            assert_eq!(stats.discovered, expected.len() as u64, "{context}");
        }
    }

    let listed = session_ids(ctx, agent);
    assert_eq!(listed.data.as_ref(), Some(&expected), "{context}");
    assert_eq!(codes(&listed), noted, "{context}");
    assert!(!listed.incomplete, "{context}");

    let options = TimelineOptions {
        filter: everywhere(agent),
        since: 0,
        until: 4_000_000_000_000,
        idle_ms: 60_000,
    };
    let activity = timeline(ctx, &options, &RefreshOptions::QUERY).unwrap();
    assert_eq!(codes(&activity), noted, "{context}");
    let active = activity.data.unwrap().sessions;
    assert_eq!(active.len(), expected.len(), "{context}");

    let last = TailOptions {
        max_entries: 5,
        kinds: BTreeSet::new(),
    };
    let page = ReadOptions {
        mode: ReadMode::Full,
        max_chars: 1000,
        offset: 0,
        window: None,
    };
    let query = &RefreshOptions::QUERY;
    let target = key(agent, HIDDEN);
    let errors = [
        entries(ctx, &target, query, &mut |_| panic!("{context}")).unwrap_err(),
        entries(ctx, &target, &RefreshOptions::FULL, &mut |_| {
            panic!("{context}")
        })
        .unwrap_err(),
        read(ctx, &target, &page, query).unwrap_err(),
        tail(ctx, &target, &last).unwrap_err(),
    ];
    for error in errors {
        assert!(error.to_string().contains("exclusion list"), "{error}");
    }
    if !whole_store {
        let target = key(agent, SHOWN);
        let mut texts = Vec::new();
        let found = entries(ctx, &target, query, &mut |entry| {
            texts.push(entry.text);
            Ok(())
        })
        .unwrap();
        assert_eq!(found.diagnostics, [], "{context}");
        assert_eq!(texts, ["harmless"], "{context}");
        let ended = tail(ctx, &target, &last).unwrap();
        assert_eq!(ended.diagnostics, [], "{context}");
        assert_eq!(ended.data.unwrap().entries.len(), 1, "{context}");
        let opened = read(ctx, &target, &page, query).unwrap();
        assert_eq!(opened.diagnostics, [], "{context}");
        assert!(opened.data.unwrap().text.contains("harmless"), "{context}");
    }
    assert_eq!(
        holding(&ctx.index_dir, b"leakedword"),
        Vec::<PathBuf>::new(),
        "{context}"
    );
}

fn check_reader(agent: Agent) {
    std::thread::scope(|scope| {
        for way in [Way::Session, Way::File, Way::Folder] {
            scope.spawn(move || check_way(agent, way));
        }
    });
}

fn check_way(agent: Agent, way: Way) {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path()).with_coverage(Coverage::Compact, true);
    place(&ctx, agent, SHOWN, "harmless");
    let placed = place(&ctx, agent, HIDDEN, MARKER);
    let exclusions = match way {
        Way::Session => list(&[format!("{agent}:{HIDDEN}")], &[]),
        Way::File => list(&[], &[&placed.files[0]]),
        Way::Folder => list(&[], &[&placed.folder]),
    };
    let _locked = trap(&ctx, agent, way, &placed);
    let mut control = ctx.clone();
    control.index_dir = dir.path().join("control");
    check_every_command(&ctx.with_exclusions(exclusions), agent, way, &control);
}

#[cfg(target_os = "linux")]
#[test]
fn listed_transcripts_receive_no_open_events_during_live_or_indexed_queries() {
    use rustix::{fs::inotify, io::Errno};
    use std::mem::MaybeUninit;

    for by_id in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let ctx = support::context(dir.path());
        let shown = claude(&ctx, SHOWN, "harmless");
        let hidden = shown.with_file_name(format!("{HIDDEN}.jsonl"));
        fs::rename(claude(&ctx, HIDDEN, MARKER), &hidden).unwrap();
        let guarded = if by_id {
            holding_ids(&ctx, &[HIDDEN])
        } else {
            ctx.clone().with_exclusions(list(&[], &[&hidden]))
        };
        let watch = inotify::init(inotify::CreateFlags::NONBLOCK).unwrap();
        let observe =
            |path: &Path| inotify::add_watch(&watch, path, inotify::WatchFlags::OPEN).unwrap();
        let hidden_watch = observe(&hidden);
        let shown_watch = observe(&shown);
        let opened = || {
            let mut buffer = [MaybeUninit::uninit(); 512];
            let mut reader = inotify::Reader::new(&watch, &mut buffer);
            let mut seen = BTreeSet::new();
            loop {
                match reader.next() {
                    Ok(event) => {
                        assert_eq!(event.events(), inotify::ReadFlags::OPEN);
                        seen.insert(event.wd());
                    }
                    Err(Errno::WOULDBLOCK) => return seen,
                    Err(error) => panic!("{error}"),
                }
            }
        };
        let query = |ctx| hits(ctx, Agent::Claude, "harmless");
        assert_eq!(query(&guarded).data.unwrap(), [SHOWN]);
        assert_eq!(opened(), BTreeSet::from([shown_watch]));
        assert_eq!(session_ids(&guarded, Agent::Claude).data.unwrap(), [SHOWN]);
        assert_eq!(query(&guarded).data.unwrap(), [SHOWN]);
        assert_eq!(opened(), BTreeSet::from([shown_watch]));
        let mut control = ctx;
        control.index_dir = dir.path().join("control-index");
        assert_eq!(
            hits(&control, Agent::Claude, "leakedword").data.unwrap(),
            [HIDDEN]
        );
        assert_eq!(opened(), BTreeSet::from([hidden_watch, shown_watch]));
    }
}

#[test]
fn listed_claude_sessions_are_never_opened() {
    check_reader(Agent::Claude);
}
#[test]
fn listed_codex_sessions_are_never_opened() {
    check_reader(Agent::Codex);
}
#[test]
fn listed_droid_sessions_are_never_opened() {
    check_reader(Agent::Droid);
}
#[test]
fn listed_pi_sessions_are_never_opened() {
    check_reader(Agent::Pi);
}
#[test]
fn listed_cursor_sessions_are_never_opened() {
    check_reader(Agent::Cursor);
}
#[test]
fn listed_antigravity_sessions_are_never_opened() {
    check_reader(Agent::Antigravity);
}
#[test]
fn listed_devin_sessions_are_never_read() {
    check_reader(Agent::Devin);
}
#[test]
fn listed_opencode_sessions_are_never_read() {
    check_reader(Agent::Opencode);
}

#[test]
fn an_id_also_hides_archive_copies_and_subagent_folders() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    claude(&ctx, SHOWN, "harmless");
    let transcript = fs::read(claude(&ctx, HIDDEN, MARKER)).unwrap();
    let copies = [
        ctx.roots
            .archive
            .as_ref()
            .unwrap()
            .join(format!("claude/2026-{HIDDEN}.jsonl")),
        ctx.roots
            .claude_projects
            .join(format!("app/{HIDDEN}/subagents/agent-1.jsonl")),
    ];
    let _locked: Vec<_> = copies
        .iter()
        .map(|copy| {
            fs::create_dir_all(copy.parent().unwrap()).unwrap();
            fs::write(copy, &transcript).unwrap();
            Locked::new(copy)
        })
        .collect();
    let ctx = ctx.with_exclusions(list(&[format!("claude:{HIDDEN}")], &[]));
    let found = session_ids(&ctx, Agent::Claude);
    assert_eq!(found.data.as_deref(), Some(&[SHOWN.to_owned()][..]));
    assert_eq!(codes(&found), ["sessions_excluded"]);
}

#[test]
fn a_listed_session_is_dropped_when_only_its_header_names_it() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    let path = claude(&ctx, HIDDEN, MARKER);
    let renamed = ctx.roots.claude_projects.join("app/renamed.jsonl");
    fs::create_dir_all(renamed.parent().unwrap()).unwrap();
    fs::rename(path, renamed).unwrap();
    let ctx = ctx.with_exclusions(list(&[format!("claude:{HIDDEN}")], &[]));
    let found = session_ids(&ctx, Agent::Claude);
    assert_eq!(found.data.as_deref(), Some(&[][..]));
    assert_eq!(codes(&found), ["sessions_excluded"]);
    assert_eq!(
        holding(&ctx.index_dir, b"leakedword"),
        Vec::<PathBuf>::new()
    );
}

#[test]
fn a_listed_companion_hides_its_session() {
    for (agent, above) in [
        (Agent::Droid, 0),
        (Agent::Cursor, 0),
        (Agent::Cursor, 1),
        (Agent::Cursor, 2),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let ctx = support::context(dir.path());
        place(&ctx, agent, SHOWN, "harmless");
        let placed = place(&ctx, agent, HIDDEN, MARKER);
        let own = ctx.roots.cursor_chats.join("own");
        if agent == Agent::Cursor {
            fs::create_dir_all(&own).unwrap();
            fs::rename(placed.files[1].parent().unwrap(), own.join(HIDDEN)).unwrap();
        }
        let meta = own.join(HIDDEN).join("meta.json");
        let companion = if agent == Agent::Droid {
            let settings = placed.files[0].with_extension("settings.json");
            write(&settings, "{}");
            settings
        } else {
            meta.ancestors().nth(above).unwrap().to_owned()
        };
        let ctx = ctx.with_exclusions(list(&[], &[&companion]));
        let found = session_ids(&ctx, agent);
        assert_eq!(
            found.data.as_deref(),
            Some(&[SHOWN.to_owned()][..]),
            "{agent}"
        );
        assert_eq!(codes(&found), ["sessions_excluded"], "{agent}");
    }
}

#[test]
fn a_listed_title_file_is_left_out_but_its_sessions_stay() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    place(&ctx, Agent::Codex, SHOWN, "harmless");
    write(
        &ctx.roots.codex_session_index,
        &lines(&[json!({"id":SHOWN,"thread_name":MARKER,"updated_at":"2026-08-10T10:00:00Z"})]),
    );
    index_all(&ctx);
    assert_eq!(holding(&ctx.index_dir, RARE).len(), 1);
    let titles = ctx.roots.codex_session_index.clone();
    let _locked = Locked::new(&titles);
    let ctx = ctx.with_exclusions(list(&[], &[&titles]));
    let found = session_ids(&ctx, Agent::Codex);
    assert_eq!(found.data.as_deref(), Some(&[SHOWN.to_owned()][..]));
    assert_eq!(codes(&found), ["sessions_excluded"]);
    assert_eq!(holding(&ctx.index_dir, RARE), Vec::<PathBuf>::new());
}

#[test]
fn a_listed_devin_subagent_is_left_out_of_its_parents_rows() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    let store = support::devin_store(&ctx);
    support::devin_session(&store, "main", "harmless");
    store
        .execute(
            "INSERT INTO message_nodes(session_id,node_id,parent_node_id,chat_message,created_at) VALUES('main',2,NULL,?,1)",
            [format!("broken {MARKER}")],
        )
        .unwrap();
    store
        .execute_batch("INSERT INTO subagent_heads VALUES('main','helper',2,1);")
        .unwrap();
    let mut control = ctx.clone();
    control.index_dir = dir.path().join("control");
    assert!(session_ids(&control, Agent::Devin).incomplete);
    let child = ctx
        .clone()
        .with_exclusions(list(&["devin:main/helper".into()], &[]));
    for mode in [RefreshOptions::QUERY, RefreshOptions::FULL] {
        let found = sessions(&child, &everywhere(Agent::Devin), &mode).unwrap();
        assert_eq!(codes(&found), ["sessions_excluded"]);
        let ids: Vec<_> = found
            .data
            .unwrap()
            .into_iter()
            .map(|session| session.key.id)
            .collect();
        assert_eq!(ids, ["main"]);
    }
    let parent = ctx.with_exclusions(list(&["devin:main".into()], &[]));
    let found = session_ids(&parent, Agent::Devin);
    assert_eq!(found.data.as_deref(), Some(&[][..]));
}

fn leave_in_wal(database: &Path) {
    let connection = Connection::open(database).unwrap();
    connection
        .set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
        .unwrap();
    connection
        .execute("UPDATE entries SET source_id=source_id||'x'", [])
        .unwrap();
}

fn tombstone(ctx: &Context, id: &str) {
    let path = claude(ctx, id, MARKER);
    index_all(ctx);
    fs::remove_file(path).unwrap();
    index_all(ctx);
}

#[test]
fn forget_leaves_nothing_recoverable_in_the_index_directory() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    let mut other = support::context(&dir.path().join("other-home"));
    other.index_dir.clone_from(&ctx.index_dir);
    let index = &ctx.index_dir;
    tombstone(&ctx, "earlier-0003");
    for ctx in [&ctx, &other] {
        claude(ctx, SHOWN, "harmless");
        claude(ctx, HIDDEN, &format!("{MARKER} {}", "filler ".repeat(4000)));
        place(ctx, Agent::Opencode, HIDDEN, MARKER);
        index_all(ctx);
    }
    let database = index.join(DATABASE);
    leave_in_wal(&database);
    let stale = [
        "index-v7.sqlite3",
        "index-v7.sqlite3-wal",
        "index-v8.sqlite3",
        "index-v8.sqlite3-wal",
        "index-v99.sqlite3",
        "staging/proc-1-stale/snapshot/copy.db",
        "staging/tmp-stale/copy.db",
    ];
    for name in stale {
        write(&index.join(name), MARKER);
        fs::set_permissions(index.join(name), fs::Permissions::from_mode(0o600)).unwrap();
    }
    for name in ["staging/proc-1-stale", "staging/tmp-stale"] {
        fs::set_permissions(index.join(name), fs::Permissions::from_mode(0o700)).unwrap();
    }
    let before: BTreeSet<_> = holding(index, RARE).into_iter().collect();
    let expected = stale
        .iter()
        .map(|name| index.join(name))
        .chain([database.clone(), index.join(format!("{DATABASE}-wal"))]);
    assert_eq!(before, expected.collect());

    let _unreadable = Locked::new(&ctx.roots.claude_projects);
    let _closed = Locked::new(&ctx.roots.opencode_db);
    let excluding = ctx.clone().with_exclusions(list(
        &[format!("claude:{HIDDEN}"), format!("opencode:{HIDDEN}")],
        &[],
    ));
    let forgotten = forget(&excluding, &waiting(WAIT)).unwrap();
    assert_eq!(
        forgotten.data,
        Some(ForgetStats {
            removed: 2,
            indexes_removed: 3,
            ..ForgetStats::default()
        })
    );

    assert_eq!(holding(index, RARE), Vec::<PathBuf>::new());
    assert_eq!(holding(index, b"leakedword"), Vec::<PathBuf>::new());
    let connection = Connection::open(&database).unwrap();
    let pragma = |name: &str| -> String {
        connection
            .query_row(
                &format!("SELECT CAST({name} AS TEXT) FROM pragma_{name}"),
                [],
                |r| r.get(0),
            )
            .unwrap()
    };
    assert_eq!(pragma("journal_mode"), "wal");
    assert_eq!(pragma("auto_vacuum"), "2");
    assert_eq!(pragma("freelist_count"), "0");
    drop(connection);
    assert_eq!(fs::metadata(&database).unwrap().mode() & 0o777, 0o600);
    IndexSession::open(&other)
        .unwrap()
        .verify_integrity()
        .unwrap();
    let options = support::search_options("harmless", everywhere(Agent::Claude));
    let found = search(&other, &options, &RefreshOptions::QUERY).unwrap();
    assert_eq!(found.data.unwrap().results.len(), 1);
}

#[test]
fn forget_without_an_index_creates_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let ctx =
        support::context(dir.path()).with_exclusions(list(&[format!("claude:{HIDDEN}")], &[]));
    let forgotten = forget(&ctx, &waiting(WAIT)).unwrap();
    let expected = ForgetStats {
        unmatched: vec![format!("claude:{HIDDEN}")],
        ..ForgetStats::default()
    };
    assert_eq!(forgotten.data, Some(expected));
    assert!(!ctx.index_dir.exists());
}

const fn waiting(wait: Duration) -> ForgetOptions<'static> {
    ForgetOptions {
        wait,
        observer: None,
    }
}

type Run<'a> = (&'a str, &'a dyn Fn(&Context));

#[test]
fn a_run_with_a_list_scrubs_the_index_before_answering() {
    let last = TailOptions {
        max_entries: 1,
        kinds: BTreeSet::new(),
    };
    let runs: [Run<'_>; 3] = [
        ("sessions", &|ctx| {
            assert_eq!(session_ids(ctx, Agent::Pi).data.as_deref(), Some(&[][..]));
        }),
        ("search", &|ctx| {
            assert_eq!(hits(ctx, Agent::Claude, "harmless").data.unwrap().len(), 1);
        }),
        ("tail", &|ctx| {
            tail(ctx, &key(Agent::Claude, SHOWN), &last).unwrap();
        }),
    ];
    for (name, run) in runs {
        let dir = tempfile::tempdir().unwrap();
        let ctx = support::context(dir.path());
        claude(&ctx, SHOWN, "harmless");
        let path = claude(&ctx, HIDDEN, MARKER);
        index_all(&ctx);
        assert_eq!(holding(&ctx.index_dir, RARE).len(), 1, "{name}");
        run(&ctx.clone().with_exclusions(list(&[], &[&path])));
        assert_eq!(
            holding(&ctx.index_dir, RARE),
            Vec::<PathBuf>::new(),
            "{name}"
        );
    }
}

fn holding_ids(ctx: &Context, ids: &[&str]) -> Context {
    let ids: Vec<_> = ids.iter().map(|id| format!("claude:{id}")).collect();
    ctx.clone().with_exclusions(list(&ids, &[]))
}

fn covers(listing: &Context) -> bool {
    let check = forget_check(listing, WAIT).unwrap().data.unwrap();
    check == ForgetCheck::clear()
}

/// Pages that name deleted rows. Clearing merges them away.
fn tombstones(ctx: &Context) -> u64 {
    Connection::open(ctx.index_dir.join(DATABASE))
        .unwrap()
        .query_row(
            "SELECT count(*) FROM search_fts_data WHERE id>=?1",
            [1_i64 << 53],
            |row| row.get(0),
        )
        .unwrap()
}

fn identity(ctx: &Context) -> u64 {
    fs::metadata(ctx.index_dir.join(DATABASE)).unwrap().ino()
}

#[test]
fn an_index_is_cleared_again_only_for_what_it_may_still_hold() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    let run = |ids: &[&str]| {
        let heard = Heard(Vec::new().into());
        let options = RefreshOptions {
            observer: Some(&heard),
            ..RefreshOptions::QUERY
        };
        sessions(
            &holding_ids(&ctx, ids),
            &everywhere(Agent::Claude),
            &options,
        )
        .unwrap();
        heard.0.take().contains(&RefreshEvent::Clearing)
    };
    claude(&ctx, SHOWN, "harmless");
    fs::remove_file(claude(&ctx, HIDDEN, MARKER)).unwrap();
    index_all(&ctx);
    assert!(run(&[HIDDEN, "other-0004"]), "a new list");
    claude(&ctx, "third", "also harmless");
    index_all(&ctx);
    assert!(!run(&[HIDDEN, "other-0004"]), "nothing listed came");

    let other = claude(&ctx, "other-0004", MARKER);
    index_all(&ctx);
    assert!(!run(&[HIDDEN]), "an unrelated entry came back");
    fs::remove_file(other).unwrap();
    index_all(&ctx);
    assert!(run(&[HIDDEN, "other-0004"]), "a listed session came back");
    assert_eq!(holding(&ctx.index_dir, RARE), Vec::<PathBuf>::new());

    claude(&ctx, "fifth-0005", MARKER);
    index_all(&ctx);
    assert!(run(&["fifth-0005"]), "the list grew");
    assert_eq!(holding(&ctx.index_dir, RARE), Vec::<PathBuf>::new());
    assert!(!run(&[HIDDEN]), "both lists stay recorded");

    let newer = ctx.index_dir.join("index-v99.sqlite3");
    write(&newer, MARKER);
    fs::set_permissions(&newer, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(!run(&[HIDDEN]), "only another version's file came");
    assert!(!newer.exists());
}

#[test]
fn sessions_an_older_version_indexed_are_scrubbed() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    claude(&ctx, SHOWN, "harmless");
    index_all(&ctx);
    let listing = holding_ids(&ctx, &[HIDDEN]);
    session_ids(&listing, Agent::Claude);
    let record = ctx.index_dir.join("exclusions.json");
    let kept = fs::read(&record).unwrap();
    tombstone(&ctx, HIDDEN);
    fs::write(&record, kept).unwrap();
    fs::set_permissions(&record, fs::Permissions::from_mode(0o600)).unwrap();
    session_ids(&listing, Agent::Claude);
    assert_eq!(holding(&ctx.index_dir, RARE), Vec::<PathBuf>::new());
}

/// Makes the index claim that it was cleared for the list.
fn forge_record(listing: &Context) {
    let seq: i64 = Connection::open(listing.index_dir.join(DATABASE))
        .unwrap()
        .query_row("SELECT refresh_seq FROM settings", [], |row| row.get(0))
        .unwrap();
    let forged = json!({"refresh_seq": seq, "exclusions": listing.exclusions});
    let record = listing.index_dir.join("exclusions.json");
    write(&record, &forged.to_string());
    fs::set_permissions(&record, fs::Permissions::from_mode(0o600)).unwrap();
}

#[test]
fn an_interrupted_scrub_is_done_again() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    claude(&ctx, SHOWN, "harmless");
    claude(&ctx, HIDDEN, MARKER);
    index_all(&ctx);
    let listing = holding_ids(&ctx, &[HIDDEN]);
    forge_record(&listing);
    let store = Connection::open(ctx.index_dir.join(DATABASE)).unwrap();
    store
        .execute_batch("BEGIN; SELECT * FROM settings;")
        .unwrap();
    let error = forget(&listing, &waiting(WAIT)).unwrap_err();
    assert!(matches!(error, Error::ExclusionsBusy), "{error}");
    drop(store);
    assert!(!ctx.index_dir.join("exclusions.json").exists());
    session_ids(&listing, Agent::Claude);
    assert_eq!(holding(&ctx.index_dir, RARE), Vec::<PathBuf>::new());
}

#[test]
fn a_refresh_after_a_failed_clearing_clears_the_index() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    claude(&ctx, SHOWN, "harmless");
    let gone = claude(&ctx, "unlisted-1", MARKER);
    let held = dir.path().join("elsewhere");
    let listing = ctx.clone().with_exclusions(list(&[], &[&held]));
    index_all(&listing);
    let mut index = IndexSession::open(&listing).unwrap();
    let mut again = || index.refresh(&BTreeSet::from([Agent::Claude]), &RefreshOptions::QUERY);
    fs::remove_file(gone).unwrap();
    let staging = ctx.index_dir.join("staging");
    fs::set_permissions(&staging, fs::Permissions::from_mode(0o755)).unwrap();
    again().unwrap_err();
    fs::set_permissions(&staging, fs::Permissions::from_mode(0o700)).unwrap();
    again().unwrap();
    assert_eq!(holding(&ctx.index_dir, RARE), Vec::<PathBuf>::new());
    drop(index);
    assert!(covers(&listing));
}

#[test]
fn a_listed_row_is_removed_even_if_the_index_counts_as_cleared() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    claude(&ctx, HIDDEN, MARKER);
    index_all(&ctx);
    let listing = holding_ids(&ctx, &[HIDDEN]);
    forge_record(&listing);
    session_ids(&listing, Agent::Pi);
    assert_eq!(holding(&ctx.index_dir, RARE), Vec::<PathBuf>::new());
}

#[test]
fn text_kept_from_a_files_earlier_session_goes_with_that_session() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    let path = place(&ctx, Agent::Pi, HIDDEN, MARKER).files.remove(0);
    let neutral = ctx.roots.pi_sessions.join("neutral.jsonl");
    fs::rename(path, neutral).unwrap();
    index_all(&ctx);
    Connection::open(ctx.index_dir.join(DATABASE))
        .unwrap()
        .execute("UPDATE sources SET id='later',status='failed'", [])
        .unwrap();
    let listing = ctx
        .clone()
        .with_exclusions(list(&[format!("pi:{HIDDEN}")], &[]));
    let forgotten = forget(&listing, &waiting(WAIT)).unwrap().data.unwrap();
    assert_eq!((forgotten.removed, forgotten.unmatched), (1, Vec::new()));
    assert_eq!(holding(&ctx.index_dir, RARE), Vec::<PathBuf>::new());
}

#[test]
fn forget_rewrites_an_index_that_already_counts_as_cleared() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    claude(&ctx, SHOWN, "harmless");
    index_all(&ctx);
    let listing = holding_ids(&ctx, &[HIDDEN]);
    forget(&listing, &waiting(WAIT)).unwrap();
    let cleared = identity(&ctx);
    forget(&listing, &waiting(WAIT)).unwrap();
    assert_ne!(identity(&ctx), cleared);
}

fn varied(seed: u32) -> String {
    let words: Vec<_> = (0..6000_u32)
        .map(|n| format!("{:x}", (n ^ seed).wrapping_mul(2_654_435_761)))
        .collect();
    words.join(" ")
}

#[test]
fn forget_goes_beyond_a_merge_that_an_earlier_run_left_unfinished() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    // The space before U+2E0E puts its trigram early in the partial merge.
    claude(&ctx, HIDDEN, &format!("{MARKER} end {}", varied(1)));
    index_all(&ctx);
    claude(&ctx, SHOWN, &varied(2));
    index_all(&ctx);
    let store = Connection::open(ctx.index_dir.join(DATABASE)).unwrap();
    store
        .execute_batch(
            "INSERT INTO search_fts(search_fts,rank) VALUES('usermerge',2); INSERT INTO search_fts(search_fts,rank) VALUES('merge',1);",
        )
        .unwrap();
    drop(store);
    assert_eq!(holding(&ctx.index_dir, RARE).len(), 1);
    let forgotten = forget(&holding_ids(&ctx, &[HIDDEN]), &waiting(WAIT)).unwrap();
    assert_eq!(forgotten.data.unwrap().removed, 1);
    assert_eq!(holding(&ctx.index_dir, RARE), Vec::<PathBuf>::new());
    IndexSession::open(&ctx)
        .unwrap()
        .verify_integrity()
        .unwrap();
}

#[test]
fn an_index_that_keeps_text_of_no_session_is_not_accepted_as_cleared() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    claude(&ctx, SHOWN, "harmless");
    index_all(&ctx);
    let store = Connection::open(ctx.index_dir.join(DATABASE)).unwrap();
    store
        .execute(
            "INSERT INTO search_fts(rowid,folded) VALUES(999999,?)",
            [MARKER],
        )
        .unwrap();
    store
        .execute("DELETE FROM search_fts_docsize WHERE id=999999", [])
        .unwrap();
    drop(store);
    let before = identity(&ctx);
    let listing = holding_ids(&ctx, &[HIDDEN]);
    for error in [
        forget(&listing, &waiting(WAIT)).unwrap_err(),
        IndexSession::open(&listing).err().unwrap(),
    ] {
        assert!(matches!(error, Error::ExclusionsRemain), "{error}");
    }
    assert_eq!(identity(&ctx), before);
    assert!(!ctx.index_dir.join("exclusions.json").exists());
}

#[test]
fn a_log_without_a_usable_database_is_deleted() {
    let last = TailOptions {
        max_entries: 1,
        kinds: BTreeSet::new(),
    };
    let runs: [Run<'_>; 3] = [
        ("forget", &|ctx| {
            let forgotten = forget(ctx, &waiting(WAIT)).unwrap().data.unwrap();
            assert_eq!(forgotten.indexes_removed, 1);
        }),
        ("sessions", &|ctx| {
            session_ids(ctx, Agent::Claude);
        }),
        ("tail", &|ctx| {
            tail(ctx, &key(Agent::Claude, SHOWN), &last).unwrap();
        }),
    ];
    for (name, run) in runs {
        for removed in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let ctx = support::context(dir.path());
            claude(&ctx, SHOWN, "harmless");
            claude(&ctx, HIDDEN, MARKER);
            index_all(&ctx);
            let database = ctx.index_dir.join(DATABASE);
            leave_in_wal(&database);
            if removed {
                fs::remove_file(&database).unwrap();
            } else {
                fs::write(&database, "").unwrap();
            }
            let log = ctx.index_dir.join(format!("{DATABASE}-wal"));
            assert_eq!(holding(&ctx.index_dir, RARE), [log]);
            let listing = holding_ids(&ctx, &[HIDDEN]);
            write(
                &ctx.index_dir.join("exclusions.json"),
                &json!({"refresh_seq": 0, "exclusions": listing.exclusions}).to_string(),
            );
            fs::set_permissions(
                ctx.index_dir.join("exclusions.json"),
                fs::Permissions::from_mode(0o600),
            )
            .unwrap();
            run(&listing);
            let left = holding(&ctx.index_dir, RARE);
            assert_eq!(left, Vec::<PathBuf>::new(), "{name} {removed}");
        }
    }
}

#[test]
fn a_run_that_drops_a_moved_session_clears_its_text_at_once() {
    for outside in [false, true] {
        for unlisted_run_first in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let ctx = support::context(dir.path());
            let old = claude(&ctx, HIDDEN, MARKER);
            claude(&ctx, SHOWN, "harmless");
            index_all(&ctx);
            let quarantine = if outside {
                dir.path().join("quarantine")
            } else {
                ctx.roots.claude_projects.join("quarantine")
            };
            let new = quarantine.join("moved.jsonl");
            fs::create_dir_all(&quarantine).unwrap();
            fs::rename(old, &new).unwrap();
            let listing = ctx.clone().with_exclusions(list(&[], &[&new]));
            let forgotten = forget(&listing, &waiting(WAIT)).unwrap().data.unwrap();
            let entry = fs::canonicalize(&new).unwrap().display().to_string();
            assert_eq!((forgotten.removed, forgotten.unmatched), (0, vec![entry]));
            assert_eq!(holding(&ctx.index_dir, RARE).len(), 1);
            if unlisted_run_first && outside {
                index_all(&ctx);
            }
            let found = session_ids(&listing, Agent::Claude);
            assert_eq!(found.data.unwrap(), [SHOWN]);
            assert_eq!(holding(&ctx.index_dir, RARE), Vec::<PathBuf>::new());
        }
    }
}

#[test]
fn a_run_that_replaces_another_session_clears_its_text_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    let path = ctx.roots.pi_sessions.join("reused.jsonl");
    let reuse = |id: &str, text: &str| {
        let placed = place(&ctx, Agent::Pi, id, text).files.remove(0);
        fs::rename(placed, &path).unwrap();
    };
    reuse("earlier", MARKER);
    index_all(&ctx);
    let moved = dir.path().join("quarantine/moved.jsonl");
    let listing = ctx.clone().with_exclusions(list(&[], &[&moved]));
    session_ids(&listing, Agent::Claude);
    assert_eq!(holding(&ctx.index_dir, RARE).len(), 1);
    reuse(SHOWN, "harmless");
    assert_eq!(session_ids(&listing, Agent::Pi).data.unwrap(), [SHOWN]);
    assert_eq!(holding(&ctx.index_dir, RARE), Vec::<PathBuf>::new());
}

#[test]
fn a_dropped_session_waits_for_other_processes_before_it_answers() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    let gone = claude(&ctx, "earlier", MARKER);
    index_all(&ctx);
    let moved = dir.path().join("quarantine/moved.jsonl");
    let listing = ctx.clone().with_exclusions(list(&[], &[&moved]));
    let mut index = IndexSession::open_with_timeout(&listing, Duration::from_millis(50)).unwrap();
    let reader = File::open(ctx.index_dir.join("lifecycle.lock")).unwrap();
    reader.lock_shared().unwrap();
    fs::remove_file(gone).unwrap();
    let agents = BTreeSet::from([Agent::Claude]);
    let error = index.refresh(&agents, &RefreshOptions::QUERY).unwrap_err();
    assert!(matches!(error, Error::ExclusionsBusy), "{error}");
    drop((index, reader));
    session_ids(&listing, Agent::Pi);
    assert_eq!(holding(&ctx.index_dir, RARE), Vec::<PathBuf>::new());
}

#[test]
fn forget_removes_notes_about_listed_files() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    let chat = place(&ctx, Agent::Cursor, "chat-3", "text").files.remove(1);
    let transcript = place(&ctx, Agent::Cursor, "chat-3", "text").files.remove(0);
    let alias = dir.path().join("alias");
    let folder = dir.path().join("folder");
    fs::create_dir_all(&folder).unwrap();
    std::os::unix::fs::symlink(&folder, &alias).unwrap();
    index_all(&ctx);
    let note = |source: &str, message: &str| Diagnostic {
        agent: Some(Agent::Cursor),
        source: Some(source.into()),
        code: "source_unavailable".into(),
        message: message.into(),
    };
    let kept = note("/fixture/open-0002.jsonl", "harmless");
    let rollout = ctx.roots.codex_sessions.join("unreadable.jsonl");
    let compressed = rollout.with_extension("jsonl.zst");
    let notes = [
        note(&format!("/fixture/store.db#session={HIDDEN}/child"), ""),
        note(&alias.join("one.jsonl").to_string_lossy(), ""),
        note(&rollout.to_string_lossy(), ""),
        note(&transcript.to_string_lossy(), ""),
        note("/fixture", &format!("could not read {HIDDEN}")),
        kept.clone(),
    ];
    let store = Connection::open(ctx.index_dir.join(DATABASE)).unwrap();
    let update = "UPDATE refresh_runs SET diagnostics=? WHERE agent='cursor'";
    let changed = store
        .execute(update, [serde_json::to_string(&notes).unwrap()])
        .unwrap();
    assert_eq!(changed, 1);
    drop(store);
    let exclusions = list(
        &[format!("claude:{HIDDEN}")],
        &[&chat, &folder, &compressed],
    );
    forget(&ctx.clone().with_exclusions(exclusions), &waiting(WAIT)).unwrap();
    let left: String = Connection::open(ctx.index_dir.join(DATABASE))
        .unwrap()
        .query_row(
            "SELECT diagnostics FROM refresh_runs WHERE agent='cursor'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Vec<Diagnostic>>(&left).unwrap(),
        [kept]
    );
}

#[test]
fn a_run_with_a_list_never_answers_for_one_without() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    claude(&ctx, SHOWN, "harmless");
    let published = |ctx: &Context| -> i64 {
        index_all(ctx);
        Connection::open(ctx.index_dir.join(DATABASE))
            .unwrap()
            .query_row("SELECT max(published_seq) FROM refresh_runs", [], |row| {
                row.get(0)
            })
            .unwrap()
    };
    assert_eq!(published(&holding_ids(&ctx, &[HIDDEN])), 0);
    assert_eq!(published(&ctx), 2);
}

#[test]
fn an_empty_list_forgets_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    claude(&ctx, HIDDEN, MARKER);
    index_all(&ctx);
    let before = identity(&ctx);
    let forgotten = forget(&holding_ids(&ctx, &[]), &waiting(WAIT)).unwrap();
    assert_eq!(forgotten.data, Some(ForgetStats::default()));
    assert_eq!(identity(&ctx), before);
}

#[test]
fn copies_a_killed_run_left_behind_are_removed() {
    let dir = tempfile::tempdir().unwrap();
    let scratch = dir.path().join("scratch");
    let ctx = support::context(dir.path()).with_scratch_dir(scratch.clone());
    claude(&ctx, SHOWN, "harmless");
    index_all(&ctx);
    let listing = holding_ids(&ctx, &[HIDDEN]);
    session_ids(&listing, Agent::Claude);
    let leave = |staging: &Path| {
        let left = staging.join("proc-1-dead");
        write(&left.join("snapshot.db"), MARKER);
        write(&left.join("owner.lock"), "");
        for (path, mode) in [
            (staging.to_owned(), 0o700),
            (left.clone(), 0o700),
            (left.join("owner.lock"), 0o600),
        ] {
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        }
        left
    };
    let last = TailOptions {
        max_entries: 1,
        kinds: BTreeSet::new(),
    };
    let left = leave(&ctx.index_dir.join("staging"));
    tail(&listing, &key(Agent::Claude, SHOWN), &last).unwrap();
    assert!(!left.exists());
    let left = leave(&scratch);
    session_ids(&listing, Agent::Claude);
    assert!(!left.exists());
    let left = leave(&scratch);
    let mut listing = listing.with_scratch_dir("scratch".into());
    listing.cwd = dir.path().into();
    forget(&listing, &waiting(WAIT)).unwrap();
    assert!(!left.exists());
}

#[test]
fn indexed_sessions_go_by_their_folder_or_companion_too() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    let transcript = fs::read_to_string(claude(&ctx, SHOWN, MARKER)).unwrap();
    fs::remove_dir_all(&ctx.roots.claude_projects).unwrap();
    let child = format!("app/{HIDDEN}/subagents/agent-1.jsonl");
    write(&ctx.roots.claude_projects.join(child), &transcript);
    let chat = place(&ctx, Agent::Cursor, SHOWN, MARKER).files.remove(1);
    fs::remove_file(&chat).unwrap();
    index_all(&ctx);
    let by_id = holding_ids(&ctx, &[HIDDEN]);
    let by_chat = ctx
        .clone()
        .with_exclusions(list(&[], &[chat.parent().unwrap()]));
    for listing in [by_id, by_chat] {
        assert_eq!(holding(&ctx.index_dir, RARE).len(), 1);
        let forgotten = forget(&listing, &waiting(WAIT)).unwrap();
        assert_eq!(forgotten.data.unwrap().removed, 1);
    }
    assert_eq!(holding(&ctx.index_dir, RARE), Vec::<PathBuf>::new());
}

#[test]
fn a_possible_cursor_companion_hides_a_shared_archive_before_format_detection() {
    for (agent, companion) in [
        (Agent::Claude, ""),
        (Agent::Claude, "meta.json"),
        (Agent::Cursor, "meta.json"),
        (Agent::Cursor, "store.db"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let ctx = support::context(dir.path());
        let placed = place(&ctx, agent, SHOWN, MARKER);
        let archived = ctx
            .roots
            .archive
            .clone()
            .unwrap()
            .join(format!("label/{SHOWN}.jsonl"));
        fs::create_dir_all(archived.parent().unwrap()).unwrap();
        fs::rename(&placed.files[0], &archived).unwrap();
        index_all(&ctx);
        assert_eq!(holding(&ctx.index_dir, RARE).len(), 1);
        let listed = archived.with_extension("").join(companion);
        let ctx = ctx.with_exclusions(list(&[], &[&listed]));
        let forgotten = forget(&ctx, &waiting(WAIT)).unwrap();
        assert_eq!(forgotten.data.unwrap().removed, 1, "{agent}");
        assert_eq!(
            holding(&ctx.index_dir, RARE),
            Vec::<PathBuf>::new(),
            "{agent}"
        );
        let found = session_ids(&ctx, agent);
        assert_eq!(codes(&found), ["sessions_excluded"], "{agent}");
        assert!(!found.incomplete, "{agent}");
        assert_eq!(found.data.unwrap(), Vec::<String>::new(), "{agent}");
    }
}

#[test]
fn a_cursor_row_older_than_its_chat_folder_is_still_matched() {
    for above in [0, 1] {
        let dir = tempfile::tempdir().unwrap();
        let ctx = support::context(dir.path());
        let chat = place(&ctx, Agent::Cursor, HIDDEN, MARKER).files.remove(1);
        place(&ctx, Agent::Cursor, SHOWN, "harmless");
        let folder = chat.parent().unwrap();
        fs::remove_dir_all(folder).unwrap();
        index_all(&ctx);
        let own = ctx.roots.cursor_chats.join("own").join(HIDDEN);
        fs::create_dir_all(&own).unwrap();
        let listed = own.ancestors().nth(above).unwrap();
        let listing = ctx.clone().with_exclusions(list(&[], &[listed]));

        let forgotten = forget(&listing, &waiting(WAIT)).unwrap();
        assert_eq!(forgotten.data.unwrap().removed, 1, "{above}");
        assert_eq!(holding(&ctx.index_dir, RARE), Vec::<PathBuf>::new());
        let found = session_ids(&listing, Agent::Cursor);
        assert_eq!(found.data.unwrap(), [SHOWN], "{above}");
    }
}

#[test]
fn a_listed_live_antigravity_folder_leaves_an_archived_session_reusable() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    let live = place(&ctx, Agent::Antigravity, HIDDEN, MARKER);
    let archived = ctx
        .roots
        .archive
        .as_ref()
        .unwrap()
        .join(format!("{SHOWN}.jsonl"));
    fs::create_dir_all(archived.parent().unwrap()).unwrap();
    fs::copy(&live.files[0], &archived).unwrap();
    let listing = ctx
        .clone()
        .with_exclusions(list(&[], &[&ctx.roots.antigravity_data]));
    let agents = BTreeSet::from([Agent::Antigravity]);
    let first = refresh(&listing, &agents, &RefreshOptions::FULL).unwrap();
    assert_eq!(first.data.unwrap().reparsed, 1);
    let next = refresh(&listing, &agents, &RefreshOptions::FULL).unwrap();
    assert!(!next.incomplete, "{:?}", next.diagnostics);
    let counts = next.data.unwrap();
    assert_eq!((counts.reused, counts.reparsed), (1, 0));
    let forgotten = forget(&listing, &waiting(WAIT)).unwrap();
    assert_eq!(forgotten.data.unwrap().removed, 0);
    assert_eq!(
        session_ids(&listing, Agent::Antigravity).data.unwrap(),
        [SHOWN]
    );
}

#[test]
fn an_unmatched_archive_path_requires_all_archive_readers() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    let mut agents = BTreeSet::from([
        Agent::Claude,
        Agent::Codex,
        Agent::Cursor,
        Agent::Droid,
        Agent::Pi,
    ]);
    for &agent in &agents {
        place(&ctx, agent, SHOWN, "visible");
    }
    place(&ctx, Agent::Antigravity, SHOWN, "visible");
    let path = ctx.roots.archive.as_ref().unwrap().join("missing.jsonl");
    let listing = ctx.with_exclusions(list(&[], &[&path]));
    let first = refresh(&listing, &agents, &RefreshOptions::FULL).unwrap();
    assert!(first.diagnostics.is_empty(), "{:?}", first.diagnostics);
    agents.insert(Agent::Antigravity);
    let all = refresh(&listing, &agents, &RefreshOptions::FULL).unwrap();
    assert_eq!(codes(&all), ["sessions_excluded"]);
    assert!(all.diagnostics[0].message.contains(path.to_str().unwrap()));
}

#[test]
fn every_antigravity_file_of_a_session_hides_it_and_shared_ones_do_not() {
    let own = [
        format!("conversations/{HIDDEN}.pb"),
        format!("conversations/{HIDDEN}.db"),
        format!("conversations/{HIDDEN}.db-wal"),
        format!("annotations/{HIDDEN}.pbtxt"),
        format!("brain/{HIDDEN}/.system_generated/logs/transcript.jsonl"),
    ];
    let shared = ["conversation_summaries.db", "history.jsonl"].map(String::from);
    let both = [HIDDEN, SHOWN];
    for (files, expected) in [(&own[..], &both[1..]), (&shared[..], &both[..])] {
        for file in files {
            let dir = tempfile::tempdir().unwrap();
            let ctx = support::context(dir.path());
            let root = ctx.roots.antigravity_data.clone();
            for id in both {
                place(&ctx, Agent::Antigravity, id, "harmless");
                fs::remove_file(root.join(format!("conversations/{id}.pb"))).unwrap();
                fs::remove_dir_all(root.join("brain").join(id)).unwrap();
                Connection::open(root.join(format!("conversations/{id}.db")))
                    .unwrap()
                    .execute_batch(include_str!("fixtures/antigravity-steps-schema.sql"))
                    .unwrap();
            }
            let store = Connection::open(root.join("conversation_summaries.db")).unwrap();
            store
                .execute("UPDATE conversation_summaries SET step_count=0", [])
                .unwrap();
            drop(store);
            let file = root.join(file);
            if !file.exists() {
                write(&file, "");
            }
            let _locked = Locked::new(&file);
            let ctx = ctx.with_exclusions(list(&[], &[&file]));
            let found = session_ids(&ctx, Agent::Antigravity);
            let mut ids = found.data.clone().unwrap();
            ids.sort();
            assert_eq!(ids, expected, "{}", file.display());
            assert_eq!(codes(&found), ["sessions_excluded"], "{}", file.display());
            assert!(!found.incomplete, "{}", file.display());
        }
    }
}

struct Heard(std::cell::RefCell<Vec<RefreshEvent>>);
impl Observer for Heard {
    fn observe(&self, event: RefreshEvent) {
        self.0.borrow_mut().push(event);
    }
}

#[test]
fn a_rewrite_is_announced_and_a_covered_list_shares_the_index() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    claude(&ctx, SHOWN, "harmless");
    index_all(&ctx);
    let listing = holding_ids(&ctx, &[HIDDEN]);
    let heard = Heard(Vec::new().into());
    let clearings = || {
        let options = RefreshOptions {
            observer: Some(&heard),
            ..RefreshOptions::QUERY
        };
        sessions(&listing, &everywhere(Agent::Claude), &options).unwrap();
        heard
            .0
            .take()
            .into_iter()
            .filter(|event| *event == RefreshEvent::Clearing)
            .count()
    };
    assert_eq!(clearings(), 1);
    assert_eq!(clearings(), 0);
    let reader = File::open(ctx.index_dir.join("lifecycle.lock")).unwrap();
    reader.lock_shared().unwrap();
    IndexSession::open_with_timeout(&listing, Duration::from_millis(50)).unwrap();
}

#[test]
fn a_waiting_run_goes_on_once_another_process_has_cleared_the_index() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    claude(&ctx, SHOWN, "harmless");
    index_all(&ctx);
    let listing = holding_ids(&ctx, &[HIDDEN]);
    session_ids(&listing, Agent::Claude);
    let record = ctx.index_dir.join("exclusions.json");
    let aside = ctx.index_dir.join("aside");
    fs::rename(&record, &aside).unwrap();
    let reader = File::open(ctx.index_dir.join("lifecycle.lock")).unwrap();
    reader.lock_shared().unwrap();
    std::thread::scope(|scope| {
        let waiting = scope.spawn(|| IndexSession::open_with_timeout(&listing, WAIT).map(drop));
        std::thread::sleep(Duration::from_millis(300));
        assert!(!waiting.is_finished());
        fs::rename(&aside, &record).unwrap();
        waiting.join().unwrap().unwrap();
    });
}

fn outdate(ctx: &Context) {
    let database = ctx.index_dir.join(DATABASE);
    let _ = fs::remove_file(&database);
    let store = Connection::open(&database).unwrap();
    store
        .execute_batch("CREATE TABLE settings(id INTEGER PRIMARY KEY);")
        .unwrap();
    store
        .pragma_update(None, "user_version", index::VERSION)
        .unwrap();
    drop(store);
    fs::set_permissions(&database, fs::Permissions::from_mode(0o600)).unwrap();
}

#[test]
fn an_index_with_an_outdated_layout_is_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    claude(&ctx, SHOWN, "harmless");
    index_all(&ctx);
    let database = ctx.index_dir.join(DATABASE);
    outdate(&ctx);
    let found = session_ids(&holding_ids(&ctx, &[HIDDEN]), Agent::Claude);
    assert_eq!(found.data.unwrap(), [SHOWN]);
    outdate(&ctx);
    let forgotten = forget(&holding_ids(&ctx, &[HIDDEN]), &waiting(WAIT)).unwrap();
    let expected = ForgetStats {
        removed: 0,
        indexes_removed: 1,
        unmatched: vec![format!("claude:{HIDDEN}")],
        ..ForgetStats::default()
    };
    assert_eq!(forgotten.data, Some(expected));
    assert!(!database.exists());
}

#[test]
fn forget_fails_when_it_cannot_look_at_the_index() {
    let dir = tempfile::tempdir().unwrap();
    let mut ctx = support::context(dir.path());
    write(&dir.path().join("file"), "");
    ctx.index_dir = dir.path().join("file/index");
    let error = forget(&holding_ids(&ctx, &[HIDDEN]), &waiting(WAIT)).unwrap_err();
    assert!(matches!(error, Error::Io { .. }), "{error}");
}

#[test]
fn a_listed_devin_subagent_leaves_compacted_turns_and_siblings() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    let store = support::devin_store(&ctx);
    support::devin_session(&store, "main", "early turn");
    let message = |text: &str| {
        json!({"role":"user","content":text,"metadata":{"is_user_input":true,"telemetry":{"source":"user"}}}).to_string()
    };
    for (node, text, metadata) in [
        (2, message("later turn"), r#"{"summarized_from":1}"#),
        (3, format!("broken {MARKER}"), "{}"),
        (4, message("sibling turn"), "{}"),
    ] {
        store
            .execute(
                "INSERT INTO message_nodes(session_id,node_id,parent_node_id,chat_message,created_at,metadata) VALUES('main',?,NULL,?,1,?)",
                params![node, text, metadata],
            )
            .unwrap();
    }
    support::devin_session(&store, "two", "second session");
    store
        .execute(
            "INSERT INTO message_nodes(session_id,node_id,parent_node_id,chat_message,created_at,metadata) VALUES('two',3,NULL,?,1,'{}')",
            [message("its subagent")],
        )
        .unwrap();
    store
        .execute_batch("INSERT INTO subagent_heads VALUES('two','child',3,1); UPDATE sessions SET main_chain_id=2 WHERE id='main'; INSERT INTO subagent_heads VALUES('main','helper',3,1); INSERT INTO subagent_heads VALUES('main','other',4,1);")
        .unwrap();
    let ctx = ctx.with_exclusions(list(&["devin:main/helper".into()], &[]));
    for (id, expected) in [
        ("main", &["early turn", "later turn"][..]),
        ("main/other", &["sibling turn"]),
    ] {
        for options in [RefreshOptions::QUERY, RefreshOptions::FULL] {
            let mut texts = Vec::new();
            let found = entries(&ctx, &key(Agent::Devin, id), &options, &mut |entry| {
                texts.push(entry.text);
                Ok(())
            })
            .unwrap();
            assert_eq!(texts, expected, "{id}");
            assert!(!found.incomplete, "{id}: {:?}", found.diagnostics);
        }
    }
}

#[test]
fn a_busy_index_fails_instead_of_keeping_listed_text() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    claude(&ctx, HIDDEN, MARKER);
    index_all(&ctx);
    let listing = ctx
        .clone()
        .with_exclusions(list(&[format!("claude:{HIDDEN}")], &[]));
    let reader = File::open(ctx.index_dir.join("lifecycle.lock")).unwrap();
    reader.lock_shared().unwrap();
    let short = Duration::from_millis(50);
    let failures = [
        forget(&listing, &waiting(short)).unwrap_err(),
        IndexSession::open_with_timeout(&listing, short)
            .err()
            .unwrap(),
    ];
    for error in failures {
        assert!(matches!(error, Error::ExclusionsBusy), "{error}");
    }
    reader.unlock().unwrap();
    reader.lock().unwrap();
    let error = IndexSession::open_with_timeout(&listing, short)
        .err()
        .unwrap();
    assert!(matches!(error, Error::ExclusionsBusy), "{error}");
    reader.unlock().unwrap();
    assert_eq!(
        forget(&listing, &waiting(short))
            .unwrap()
            .data
            .unwrap()
            .removed,
        1
    );
}

#[test]
fn rows_another_process_adds_are_withheld_while_it_holds_the_index() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    claude(&ctx, SHOWN, "harmless");
    claude(&ctx, HIDDEN, MARKER);
    let listing = ctx
        .clone()
        .with_exclusions(list(&[format!("claude:{HIDDEN}")], &[]));
    let mut index = IndexSession::open(&listing).unwrap();
    index_all(&ctx);
    let writer = File::open(ctx.index_dir.join("writer.lock")).unwrap();
    writer.lock().unwrap();
    let options = RefreshOptions {
        wait: Duration::ZERO,
        ..RefreshOptions::QUERY
    };
    let agents = BTreeSet::from([Agent::Claude]);
    let busy = index.refresh(&agents, &options).unwrap();
    assert_eq!(codes(&busy), ["refresh_in_progress"]);
    let mut found = Vec::new();
    index
        .visit_sessions(&mut |session| {
            found.push(session.key.id);
            Ok(())
        })
        .unwrap();
    assert_eq!(found, [SHOWN]);
    let hidden = key(Agent::Claude, HIDDEN);
    assert_eq!(index.session(&hidden).unwrap(), None);
    let mut texts = Vec::new();
    index
        .visit_entries(&hidden, &mut |entry| {
            texts.push(entry.text);
            Ok(())
        })
        .unwrap();
    index
        .visit_documents(&hidden, None, &mut |document| {
            texts.push(document.text);
            Ok(())
        })
        .unwrap();
    assert_eq!(texts, Vec::<String>::new());
}

fn snapshot_tree(root: &Path) -> std::collections::BTreeMap<PathBuf, (u32, Option<Vec<u8>>)> {
    fn walk(
        base: &Path,
        dir: &Path,
        out: &mut std::collections::BTreeMap<PathBuf, (u32, Option<Vec<u8>>)>,
    ) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let meta = fs::symlink_metadata(&path).unwrap();
            let rel = path.strip_prefix(base).unwrap().to_path_buf();
            let mode = meta.permissions().mode() & 0o777;
            if meta.is_dir() {
                out.insert(rel, (mode, None));
                walk(base, &path, out);
            } else {
                out.insert(rel, (mode, Some(fs::read(&path).unwrap())));
            }
        }
    }
    let mut out = std::collections::BTreeMap::new();
    if root.exists() {
        walk(root, root, &mut out);
    }
    out
}

#[test]
fn forget_check_reports_clear_when_index_is_missing_or_empty_or_list_is_empty() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    let listing = holding_ids(&ctx, &[HIDDEN]);

    let missing = forget_check(&listing, WAIT).unwrap();
    assert!(!missing.incomplete);
    assert_eq!(missing.data, Some(ForgetCheck::clear()));
    assert!(!ctx.index_dir.exists());

    fs::create_dir(&ctx.index_dir).unwrap();
    fs::set_permissions(&ctx.index_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let before = snapshot_tree(&ctx.index_dir);
    let empty_dir = forget_check(&listing, WAIT).unwrap();
    assert_eq!(empty_dir.data, Some(ForgetCheck::clear()));
    assert_eq!(snapshot_tree(&ctx.index_dir), before);

    claude(&ctx, HIDDEN, MARKER);
    index_all(&ctx);
    let before = snapshot_tree(&ctx.index_dir);
    let empty_list = forget_check(&holding_ids(&ctx, &[]), WAIT).unwrap();
    assert_eq!(empty_list.data, Some(ForgetCheck::clear()));
    assert_eq!(snapshot_tree(&ctx.index_dir), before);
}

#[test]
fn forget_check_reports_holds_n_and_clear_without_modifying_index_dir_or_reading_stores() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    let mut other = support::context(&dir.path().join("other-home"));
    other.index_dir.clone_from(&ctx.index_dir);

    for target in [&ctx, &other] {
        claude(target, SHOWN, "harmless");
        claude(target, HIDDEN, MARKER);
        place(target, Agent::Opencode, HIDDEN, MARKER);
        index_all(target);
    }

    let _unreadable_claude = Locked::new(&ctx.roots.claude_projects);
    let _unreadable_opencode = Locked::new(&ctx.roots.opencode_db);
    let excluding = ctx.clone().with_exclusions(list(
        &[format!("claude:{HIDDEN}"), format!("opencode:{HIDDEN}")],
        &[],
    ));

    let before = snapshot_tree(&ctx.index_dir);
    let holds = forget_check(&excluding, WAIT).unwrap();
    assert!(!holds.incomplete);
    assert_eq!(holds.data, Some(ForgetCheck::holds(2)));
    assert_eq!(snapshot_tree(&ctx.index_dir), before);

    forget(&excluding, &waiting(WAIT)).unwrap();
    let after_forget = snapshot_tree(&ctx.index_dir);
    let cleared = forget_check(&excluding, WAIT).unwrap();
    assert!(!cleared.incomplete);
    assert_eq!(cleared.data, Some(ForgetCheck::clear()));
    assert_eq!(snapshot_tree(&ctx.index_dir), after_forget);
}

#[test]
fn forget_check_requires_exclusions_record_before_reporting_clear() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    claude(&ctx, SHOWN, "harmless");
    index_all(&ctx);

    let listing = holding_ids(&ctx, &[HIDDEN]);
    let before = snapshot_tree(&ctx.index_dir);
    let unscrubbed = forget_check(&listing, WAIT).unwrap();
    assert_eq!(
        unscrubbed.data,
        Some(ForgetCheck::not_checked(ForgetCheckReason::NotCleared))
    );
    assert_eq!(snapshot_tree(&ctx.index_dir), before);

    forget(&listing, &waiting(WAIT)).unwrap();
    assert_eq!(
        forget_check(&listing, WAIT).unwrap().data,
        Some(ForgetCheck::clear())
    );

    let expanded = holding_ids(&ctx, &[HIDDEN, "extra-9999"]);
    assert_eq!(
        forget_check(&expanded, WAIT).unwrap().data,
        Some(ForgetCheck::not_checked(ForgetCheckReason::NotCleared))
    );

    let record_path = ctx.index_dir.join("exclusions.json");
    let mut record: Value = serde_json::from_slice(&fs::read(&record_path).unwrap()).unwrap();
    record["refresh_seq"] = json!(999_999);
    fs::write(&record_path, serde_json::to_vec(&record).unwrap()).unwrap();
    fs::set_permissions(&record_path, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(
        forget_check(&listing, WAIT).unwrap().data,
        Some(ForgetCheck::not_checked(ForgetCheckReason::NotCleared))
    );

    fs::write(&record_path, b"not json").unwrap();
    fs::set_permissions(&record_path, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(
        forget_check(&listing, WAIT).unwrap().data,
        Some(ForgetCheck::not_checked(ForgetCheckReason::NotCleared))
    );
}

#[test]
fn forget_check_reports_other_index_versions_and_outdated_layouts() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    claude(&ctx, SHOWN, "harmless");
    index_all(&ctx);
    let listing = holding_ids(&ctx, &[HIDDEN]);
    forget(&listing, &waiting(WAIT)).unwrap();

    let legacy = ctx.index_dir.join("index-v9.sqlite3");
    write(&legacy, "old");
    fs::set_permissions(&legacy, fs::Permissions::from_mode(0o600)).unwrap();
    let before = snapshot_tree(&ctx.index_dir);
    assert_eq!(
        forget_check(&listing, WAIT).unwrap().data,
        Some(ForgetCheck::not_checked(
            ForgetCheckReason::OtherIndexVersions
        ))
    );
    assert_eq!(snapshot_tree(&ctx.index_dir), before);
    fs::remove_file(&legacy).unwrap();

    let db = ctx.index_dir.join(DATABASE);
    let conn = Connection::open(&db).unwrap();
    conn.pragma_update(None, "application_id", 1).unwrap();
    conn.close().unwrap();
    assert_eq!(
        forget_check(&listing, WAIT).unwrap().data,
        Some(ForgetCheck::not_checked(
            ForgetCheckReason::OtherIndexVersions
        ))
    );

    let conn = Connection::open(&db).unwrap();
    conn.pragma_update(None, "application_id", 2).unwrap();
    conn.pragma_update(None, "user_version", 99).unwrap();
    conn.close().unwrap();
    assert_eq!(
        forget_check(&listing, WAIT).unwrap().data,
        Some(ForgetCheck::not_checked(
            ForgetCheckReason::OtherIndexVersions
        ))
    );
}

#[test]
fn forget_check_reports_index_busy_for_exclusive_locks_wal_journal_and_staging() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    claude(&ctx, SHOWN, "harmless");
    index_all(&ctx);
    let listing = holding_ids(&ctx, &[HIDDEN]);
    forget(&listing, &waiting(WAIT)).unwrap();

    let lifecycle = File::open(ctx.index_dir.join("lifecycle.lock")).unwrap();
    lifecycle.lock_shared().unwrap();
    assert_eq!(
        forget_check(&listing, Duration::ZERO).unwrap().data,
        Some(ForgetCheck::clear())
    );
    lifecycle.unlock().unwrap();

    lifecycle.lock().unwrap();
    assert_eq!(
        forget_check(&listing, Duration::ZERO).unwrap().data,
        Some(ForgetCheck::not_checked(ForgetCheckReason::IndexBusy))
    );
    lifecycle.unlock().unwrap();

    let writer = File::open(ctx.index_dir.join("writer.lock")).unwrap();
    writer.lock().unwrap();
    assert_eq!(
        forget_check(&listing, Duration::ZERO).unwrap().data,
        Some(ForgetCheck::not_checked(ForgetCheckReason::IndexBusy))
    );
    writer.unlock().unwrap();

    let staged = ctx.index_dir.join("staging/proc-1-stale");
    fs::create_dir_all(&staged).unwrap();
    fs::set_permissions(&staged, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(
        forget_check(&listing, Duration::ZERO).unwrap().data,
        Some(ForgetCheck::not_checked(ForgetCheckReason::IndexBusy))
    );
    fs::remove_dir_all(&staged).unwrap();

    let journal = ctx.index_dir.join(format!("{DATABASE}-journal"));
    write(&journal, "pending");
    fs::set_permissions(&journal, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(
        forget_check(&listing, Duration::ZERO).unwrap().data,
        Some(ForgetCheck::not_checked(ForgetCheckReason::IndexBusy))
    );
    fs::remove_file(&journal).unwrap();

    let db = ctx.index_dir.join(DATABASE);
    leave_in_wal(&db);
    let before = snapshot_tree(&ctx.index_dir);
    assert_eq!(
        forget_check(&listing, Duration::ZERO).unwrap().data,
        Some(ForgetCheck::not_checked(ForgetCheckReason::IndexBusy))
    );
    assert_eq!(snapshot_tree(&ctx.index_dir), before);

    fs::remove_file(&db).unwrap();
    assert_eq!(
        forget_check(&listing, Duration::ZERO).unwrap().data,
        Some(ForgetCheck::not_checked(ForgetCheckReason::IndexBusy))
    );
}

#[test]
fn forget_check_reports_index_unavailable_and_rejects_unsafe_index_dir_paths() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    claude(&ctx, SHOWN, "harmless");
    index_all(&ctx);
    let listing = holding_ids(&ctx, &[HIDDEN]);
    forget(&listing, &waiting(WAIT)).unwrap();

    let symlink_index = dir.path().join("index-link");
    std::os::unix::fs::symlink(&ctx.index_dir, &symlink_index).unwrap();
    let mut bad = listing.clone();
    bad.index_dir = symlink_index;
    assert!(matches!(
        forget_check(&bad, Duration::ZERO),
        Err(Error::InvalidArgument(_))
    ));

    let mut overlapping = listing.clone();
    overlapping.index_dir = ctx.roots.claude_projects.join("nested-index");
    assert!(matches!(
        forget_check(&overlapping, Duration::ZERO),
        Err(Error::InvalidArgument(_))
    ));

    {
        let _locked = Locked::new(&ctx.index_dir);
        assert_eq!(
            forget_check(&listing, Duration::ZERO).unwrap().data,
            Some(ForgetCheck::not_checked(
                ForgetCheckReason::IndexUnavailable
            ))
        );
    }

    fs::set_permissions(&ctx.index_dir, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(
        forget_check(&listing, Duration::ZERO).unwrap().data,
        Some(ForgetCheck::not_checked(
            ForgetCheckReason::IndexUnavailable
        ))
    );
    fs::set_permissions(&ctx.index_dir, fs::Permissions::from_mode(0o700)).unwrap();

    {
        let _locked = Locked::new(&ctx.index_dir.join("exclusions.json"));
        assert_eq!(
            forget_check(&listing, Duration::ZERO).unwrap().data,
            Some(ForgetCheck::not_checked(
                ForgetCheckReason::IndexUnavailable
            ))
        );
    }

    let writer_lock = ctx.index_dir.join("writer.lock");
    let writer_lock_bytes = fs::read(&writer_lock).unwrap();
    fs::remove_file(&writer_lock).unwrap();
    assert_eq!(
        forget_check(&listing, Duration::ZERO).unwrap().data,
        Some(ForgetCheck::not_checked(
            ForgetCheckReason::IndexUnavailable
        ))
    );
    fs::write(&writer_lock, writer_lock_bytes).unwrap();
    fs::set_permissions(&writer_lock, fs::Permissions::from_mode(0o600)).unwrap();

    let db = ctx.index_dir.join(DATABASE);
    fs::write(&db, b"not a sqlite database").unwrap();
    fs::set_permissions(&db, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(
        forget_check(&listing, Duration::ZERO).unwrap().data,
        Some(ForgetCheck::not_checked(
            ForgetCheckReason::IndexUnavailable
        ))
    );

    fs::write(&db, b"").unwrap();
    fs::set_permissions(&db, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(
        forget_check(&listing, Duration::ZERO).unwrap().data,
        Some(ForgetCheck::not_checked(
            ForgetCheckReason::IndexUnavailable
        ))
    );
}

fn holding_agent_ids(ctx: &Context, agent: Agent, ids: &[&str]) -> Context {
    let refs: Vec<_> = ids.iter().map(|id| format!("{agent}:{id}")).collect();
    ctx.clone().with_exclusions(list(&refs, &[]))
}

fn claude_subagent(ctx: &Context, parent: &str, agent_id: &str, text: &str) -> PathBuf {
    let path = ctx
        .roots
        .claude_projects
        .join(format!("app/{parent}/subagents/{agent_id}.jsonl"));
    let record = json!({"type":"user","sessionId":parent,"agentId":agent_id,"uuid":"u1","cwd":"/fixture/project","timestamp":"2026-08-10T10:00:00Z","message":{"role":"user","content":text}});
    write(&path, &lines(&[record]));
    path
}

fn remove_antigravity_session(ctx: &Context, placed: &Placed, id: &str) {
    fs::remove_dir_all(&placed.folder).unwrap();
    fs::remove_file(&placed.files[1]).unwrap();
    Connection::open(ctx.roots.antigravity_data.join("conversation_summaries.db"))
        .unwrap()
        .execute(
            "DELETE FROM conversation_summaries WHERE conversation_id=?1",
            [id],
        )
        .unwrap();
}

#[test]
fn deleting_an_unlisted_session_with_an_id_only_list_skips_the_rewrite() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    claude(&ctx, SHOWN, "harmless");
    let first_gone = claude(&ctx, "unlisted-1", "temporary one");
    let second_gone = claude(&ctx, "unlisted-2", "temporary two");
    claude(&ctx, HIDDEN, MARKER);
    let listing = holding_ids(&ctx, &[HIDDEN]);
    index_all(&listing);
    assert_eq!(holding(&ctx.index_dir, RARE), Vec::<PathBuf>::new());
    let before = identity(&ctx);

    let heard = Heard(Vec::new().into());
    fs::remove_file(first_gone).unwrap();
    let options = RefreshOptions {
        observer: Some(&heard),
        ..RefreshOptions::QUERY
    };
    let listed = sessions(&listing, &everywhere(Agent::Claude), &options).unwrap();
    let mut ids: Vec<_> = listed.data.unwrap().into_iter().map(|s| s.key.id).collect();
    ids.sort();
    assert_eq!(ids, [SHOWN, "unlisted-2"]);
    assert_eq!(identity(&ctx), before);
    let events = heard.0.take();
    assert!(
        events
            .iter()
            .any(|event| matches!(event, RefreshEvent::Started(_)))
            && events
                .iter()
                .any(|event| matches!(event, RefreshEvent::Finished(_)))
            && !events.contains(&RefreshEvent::Clearing),
        "{events:?}"
    );
    assert_eq!(
        hits(&listing, Agent::Claude, "harmless").data.unwrap(),
        [SHOWN]
    );
    assert_eq!(
        hits(&listing, Agent::Claude, "leakedword").data.unwrap(),
        Vec::<String>::new()
    );
    assert_eq!(identity(&ctx), before);
    assert_eq!(holding(&ctx.index_dir, RARE), Vec::<PathBuf>::new());

    fs::remove_file(second_gone).unwrap();
    let indexed = index_all(&listing);
    assert!(!indexed.incomplete);
    assert_eq!(indexed.data.unwrap().removed, 1);
    assert_eq!(identity(&ctx), before);
}

#[test]
fn unlisted_delete_with_id_only_list_does_not_block_on_shared_readers() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    claude(&ctx, SHOWN, "harmless");
    let gone = claude(&ctx, "earlier", "temporary");
    let listing = holding_ids(&ctx, &[HIDDEN]);
    index_all(&listing);

    let mut index = IndexSession::open(&listing).unwrap();
    let reader = File::open(ctx.index_dir.join("lifecycle.lock")).unwrap();
    reader.lock_shared().unwrap();
    fs::remove_file(gone).unwrap();
    let refreshed = index
        .refresh(&BTreeSet::from([Agent::Claude]), &RefreshOptions::QUERY)
        .unwrap();
    assert!(!refreshed.incomplete);
    assert_eq!(refreshed.data.unwrap().removed, 1);
    assert!(tombstones(&ctx) > 0);
}

#[test]
fn unlisted_refresh_and_cross_agent_deletions_preserve_id_only_exclusions() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    claude(&ctx, SHOWN, "harmless");
    let gone = claude(&ctx, "unlisted-1", "temporary");
    place(&ctx, Agent::Devin, "devin-open", "devin text");
    place(&ctx, Agent::Opencode, "oc-open", "opencode text");
    let anti = place(&ctx, Agent::Antigravity, "anti-open", "antigravity text");
    let listing = holding_ids(&ctx, &[HIDDEN]);
    index_all(&listing);

    fs::remove_file(gone).unwrap();
    let unlisted = index_all(&ctx);
    assert!(!unlisted.incomplete);
    assert_eq!(unlisted.data.unwrap().removed, 1);
    assert_eq!(session_ids(&listing, Agent::Claude).data.unwrap(), [SHOWN]);
    assert_eq!(
        hits(&listing, Agent::Claude, "harmless").data.unwrap(),
        [SHOWN]
    );
    assert!(tombstones(&ctx) > 0);

    Connection::open(&ctx.roots.devin_sessions_db)
        .unwrap()
        .execute("DELETE FROM sessions WHERE id='devin-open'", [])
        .unwrap();
    Connection::open(&ctx.roots.opencode_db)
        .unwrap()
        .execute("DELETE FROM session_v2 WHERE id='oc-open'", [])
        .unwrap();
    remove_antigravity_session(&ctx, &anti, "anti-open");
    let indexed = index_all(&listing);
    assert!(!indexed.incomplete);
    assert_eq!(indexed.data.unwrap().removed, 3);
    assert!(tombstones(&ctx) > 0);
}

#[test]
fn a_list_with_paths_cleans_in_place_on_drop_while_other_runs_still_invalidate_paths() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    claude(&ctx, SHOWN, "harmless");
    let first_rare: &[u8] = "\u{2E0F}".as_bytes();
    let first_gone = claude(&ctx, "unlisted-1", "firstgone \u{2E0F}");
    let second_gone = claude(&ctx, "unlisted-2", MARKER);
    let third_gone = claude(&ctx, "unlisted-3", MARKER);
    let moved = dir.path().join("quarantine/moved.jsonl");
    let mixed = ctx
        .clone()
        .with_exclusions(list(&[format!("claude:{HIDDEN}")], &[&moved]));
    let id_only = holding_ids(&ctx, &[HIDDEN]);
    index_all(&mixed);
    let before = identity(&ctx);
    assert_eq!(holding(&ctx.index_dir, first_rare).len(), 1);

    fs::remove_file(first_gone).unwrap();
    let mut ids = session_ids(&mixed, Agent::Claude).data.unwrap();
    ids.sort();
    assert_eq!(ids, [SHOWN, "unlisted-2", "unlisted-3"]);
    assert_eq!(identity(&ctx), before);
    assert_eq!(holding(&ctx.index_dir, first_rare), Vec::<PathBuf>::new());
    assert_eq!(holding(&ctx.index_dir, b"firstgone"), Vec::<PathBuf>::new());
    assert_eq!(holding(&ctx.index_dir, RARE).len(), 1);

    fs::remove_file(second_gone).unwrap();
    let mut ids = session_ids(&id_only, Agent::Claude).data.unwrap();
    ids.sort();
    assert_eq!(ids, [SHOWN, "unlisted-3"]);
    assert!(!covers(&mixed));
    let mut ids = session_ids(&mixed, Agent::Claude).data.unwrap();
    ids.sort();
    assert_eq!(ids, [SHOWN, "unlisted-3"]);
    assert!(covers(&mixed));

    fs::remove_file(third_gone).unwrap();
    index_all(&ctx);
    assert_eq!(session_ids(&id_only, Agent::Claude).data.unwrap(), [SHOWN]);
    assert!(!covers(&mixed));
    assert_eq!(session_ids(&mixed, Agent::Claude).data.unwrap(), [SHOWN]);
    assert_eq!(identity(&ctx), before);
    assert_eq!(holding(&ctx.index_dir, RARE), Vec::<PathBuf>::new());
}

#[test]
fn replacing_a_listed_session_in_its_file_clears_the_replaced_text() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    let path = ctx.roots.pi_sessions.join("reused.jsonl");
    let reuse = |id: &str, text: &str| {
        let placed = place(&ctx, Agent::Pi, id, text).files.remove(0);
        fs::rename(placed, &path).unwrap();
    };
    reuse("earlier", "temporary");
    let listing = holding_agent_ids(&ctx, Agent::Pi, &[HIDDEN]);
    index_all(&listing);

    reuse(SHOWN, "harmless");
    assert_eq!(session_ids(&listing, Agent::Pi).data.unwrap(), [SHOWN]);
    assert!(tombstones(&ctx) > 0);

    reuse(HIDDEN, MARKER);
    index_all(&ctx);
    assert_eq!(holding(&ctx.index_dir, RARE).len(), 1);
    forge_record(&listing);
    reuse(SHOWN, "replaced harmless");
    index_all(&ctx);
    assert_eq!(session_ids(&listing, Agent::Pi).data.unwrap(), [SHOWN]);
    assert_eq!(holding(&ctx.index_dir, RARE), Vec::<PathBuf>::new());
}

#[test]
fn moving_a_listed_subagent_clears_its_text() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    let old = claude(&ctx, SHOWN, "harmless");
    let listing = holding_ids(&ctx, &[HIDDEN]);
    index_all(&listing);

    let moved = ctx.roots.claude_projects.join("app-moved/moved.jsonl");
    fs::create_dir_all(moved.parent().unwrap()).unwrap();
    fs::rename(&old, &moved).unwrap();
    assert_eq!(session_ids(&listing, Agent::Claude).data.unwrap(), [SHOWN]);
    assert!(tombstones(&ctx) > 0);

    let subagent = claude_subagent(&ctx, HIDDEN, "agent-1", MARKER);
    index_all(&ctx);
    assert_eq!(holding(&ctx.index_dir, RARE).len(), 1);
    forge_record(&listing);
    let relocated = ctx.roots.claude_projects.join("app/agent-1.jsonl");
    let updated = json!({"type":"user","sessionId":"agent-1","uuid":"u1","cwd":"/fixture/project","timestamp":"2026-08-10T10:00:00Z","message":{"role":"user","content":"harmless moved"}});
    fs::remove_file(&subagent).unwrap();
    write(&relocated, &lines(&[updated]));
    index_all(&ctx);
    let mut ids = session_ids(&listing, Agent::Claude).data.unwrap();
    ids.sort();
    assert_eq!(ids, ["agent-1", SHOWN]);
    assert_eq!(holding(&ctx.index_dir, RARE), Vec::<PathBuf>::new());
}

#[test]
fn editing_an_indexed_files_internal_id_to_a_listed_id_clears_its_text() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    claude(&ctx, SHOWN, "harmless");
    let neutral = ctx.roots.claude_projects.join("app/neutral.jsonl");
    let earlier = json!({"type":"user","sessionId":"earlier","uuid":"u1","cwd":"/fixture/project","timestamp":"2026-08-10T10:00:00Z","message":{"role":"user","content":MARKER}});
    write(&neutral, &lines(&[earlier]));
    let listing = holding_ids(&ctx, &[HIDDEN]);
    index_all(&listing);
    assert_eq!(holding(&ctx.index_dir, RARE).len(), 1);

    let became_listed = json!({"type":"user","sessionId":HIDDEN,"uuid":"u1","cwd":"/fixture/project","timestamp":"2026-08-10T10:00:00Z","message":{"role":"user","content":"now listed"}});
    write(&neutral, &lines(&[became_listed]));
    assert_eq!(session_ids(&listing, Agent::Claude).data.unwrap(), [SHOWN]);
    assert_eq!(holding(&ctx.index_dir, RARE), Vec::<PathBuf>::new());
}

#[test]
fn replacing_an_indexed_file_with_a_listed_or_dangling_symlink_clears_its_text() {
    for dangling in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let ctx = support::context(dir.path());
        claude(&ctx, SHOWN, "harmless");
        let target = if dangling {
            ctx.roots
                .claude_projects
                .join(format!("app-{HIDDEN}/{HIDDEN}.jsonl"))
        } else {
            claude(&ctx, HIDDEN, "listed target")
        };
        let alias = ctx.roots.claude_projects.join("app/alias.jsonl");
        let earlier = json!({"type":"user","sessionId":"alias-1","uuid":"u1","cwd":"/fixture/project","timestamp":"2026-08-10T10:00:00Z","message":{"role":"user","content":MARKER}});
        write(&alias, &lines(&[earlier]));
        let listing = holding_ids(&ctx, &[HIDDEN]);
        index_all(&listing);
        assert_eq!(holding(&ctx.index_dir, RARE).len(), 1);

        fs::remove_file(&alias).unwrap();
        std::os::unix::fs::symlink(&target, &alias).unwrap();
        assert_eq!(session_ids(&listing, Agent::Claude).data.unwrap(), [SHOWN]);
        assert_eq!(
            holding(&ctx.index_dir, RARE),
            Vec::<PathBuf>::new(),
            "dangling={dangling}"
        );
    }
}

#[test]
fn codex_twin_transition_clears_the_replaced_text_when_listed() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    let shown = place(&ctx, Agent::Codex, SHOWN, "harmless").files.remove(0);
    let plain = ctx.roots.codex_sessions.join("app/neutral.jsonl");
    let stamp = "2026-08-10T10:00:00Z";
    let codex_text = |id: &str, text: &str| {
        lines(&[
            json!({"type":"session_meta","timestamp":stamp,"payload":{"id":id,"cwd":"/fixture/project"}}),
            json!({"type":"response_item","timestamp":stamp,"payload":{"type":"message","role":"user","content":text}}),
        ])
    };
    write(&plain, &codex_text("earlier", MARKER));
    let listing = holding_agent_ids(&ctx, Agent::Codex, &[HIDDEN]);
    index_all(&listing);
    assert_eq!(holding(&ctx.index_dir, RARE).len(), 1);

    let shown_zst = shown.with_extension("jsonl.zst");
    let shown_bytes = fs::read(&shown).unwrap();
    fs::write(
        &shown_zst,
        ruzstd::encoding::compress_to_vec(
            shown_bytes.as_slice(),
            ruzstd::encoding::CompressionLevel::Fastest,
        ),
    )
    .unwrap();
    fs::remove_file(&shown).unwrap();
    let mut ids = session_ids(&listing, Agent::Codex).data.unwrap();
    ids.sort();
    assert_eq!(ids, ["earlier", SHOWN]);
    assert!(tombstones(&ctx) > 0);

    let listed_zst = plain.with_extension("jsonl.zst");
    let listed_body = codex_text(HIDDEN, "now listed");
    fs::write(
        &listed_zst,
        ruzstd::encoding::compress_to_vec(
            listed_body.as_bytes(),
            ruzstd::encoding::CompressionLevel::Fastest,
        ),
    )
    .unwrap();
    fs::remove_file(&plain).unwrap();
    assert_eq!(session_ids(&listing, Agent::Codex).data.unwrap(), [SHOWN]);
    assert_eq!(holding(&ctx.index_dir, RARE), Vec::<PathBuf>::new());
}

#[test]
fn antigravity_new_parent_link_clears_the_childs_text() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    place(&ctx, Agent::Antigravity, SHOWN, "harmless");
    place(&ctx, Agent::Antigravity, "child-1", MARKER);
    let listing = holding_agent_ids(&ctx, Agent::Antigravity, &[HIDDEN]);
    index_all(&listing);
    assert_eq!(holding(&ctx.index_dir, RARE).len(), 1);

    Connection::open(ctx.roots.antigravity_data.join("conversation_summaries.db"))
        .unwrap()
        .execute(
            "UPDATE conversation_summaries SET parent_conversation_id=?1 WHERE conversation_id='child-1'",
            [HIDDEN],
        )
        .unwrap();
    assert_eq!(
        session_ids(&listing, Agent::Antigravity).data.unwrap(),
        [SHOWN]
    );
    assert_eq!(holding(&ctx.index_dir, RARE), Vec::<PathBuf>::new());
}

#[test]
fn antigravity_deleted_child_is_cleared_when_an_antigravity_id_is_listed() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    place(&ctx, Agent::Antigravity, SHOWN, "harmless");
    let child = place(&ctx, Agent::Antigravity, "child-1", MARKER);
    let listing = holding_agent_ids(&ctx, Agent::Antigravity, &[HIDDEN]);
    index_all(&listing);
    assert_eq!(holding(&ctx.index_dir, RARE).len(), 1);

    remove_antigravity_session(&ctx, &child, "child-1");
    assert_eq!(
        session_ids(&listing, Agent::Antigravity).data.unwrap(),
        [SHOWN]
    );
    assert_eq!(holding(&ctx.index_dir, RARE), Vec::<PathBuf>::new());
}

#[test]
fn antigravity_summary_only_session_renamed_to_cross_agent_id_is_cleared() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    place(&ctx, Agent::Antigravity, SHOWN, "harmless");
    let store =
        Connection::open(ctx.roots.antigravity_data.join("conversation_summaries.db")).unwrap();
    store
        .execute(
            "INSERT INTO conversation_summaries(conversation_id,title,step_count,last_modified_time,workspace_uris) VALUES('earlier', ?1, 0, '2026-08-10 10:00:00+00:00', '[\"file:///fixture/project\"]')",
            [MARKER],
        )
        .unwrap();
    let listing = holding_ids(&ctx, &[HIDDEN]);
    index_all(&listing);
    assert_eq!(holding(&ctx.index_dir, RARE).len(), 1);

    store
        .execute(
            "UPDATE conversation_summaries SET conversation_id=?1 WHERE conversation_id='earlier'",
            [HIDDEN],
        )
        .unwrap();
    drop(store);
    assert_eq!(
        session_ids(&listing, Agent::Antigravity).data.unwrap(),
        [SHOWN]
    );
    assert_eq!(holding(&ctx.index_dir, RARE), Vec::<PathBuf>::new());
}

#[test]
fn db_backed_sessions_renamed_to_listed_ids_are_cleared() {
    for (agent, sessions_table, messages_table) in [
        (Agent::Devin, "sessions", "message_nodes"),
        (Agent::Opencode, "session_v2", "session_message"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let ctx = support::context(dir.path());
        place(&ctx, agent, SHOWN, "harmless");
        place(&ctx, agent, "earlier", MARKER);
        let listing = holding_agent_ids(&ctx, agent, &[HIDDEN]);
        index_all(&listing);
        assert_eq!(holding(&ctx.index_dir, RARE).len(), 1, "{agent}");

        let db = match agent {
            Agent::Devin => &ctx.roots.devin_sessions_db,
            Agent::Opencode => &ctx.roots.opencode_db,
            _ => unreachable!(),
        };
        let store = Connection::open(db).unwrap();
        store
            .execute(
                &format!("UPDATE {sessions_table} SET id=?1 WHERE id='earlier'"),
                [HIDDEN],
            )
            .unwrap();
        store
            .execute(
                &format!("UPDATE {messages_table} SET session_id=?1 WHERE session_id='earlier'"),
                [HIDDEN],
            )
            .unwrap();
        drop(store);
        assert_eq!(
            session_ids(&listing, agent).data.unwrap(),
            [SHOWN],
            "{agent}"
        );
        assert_eq!(
            holding(&ctx.index_dir, RARE),
            Vec::<PathBuf>::new(),
            "{agent}"
        );
    }
}

#[test]
fn db_backed_drop_distrusts_only_that_agent_in_exclusions_record() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    claude(&ctx, SHOWN, "harmless");
    place(&ctx, Agent::Devin, "devin-open", "devin text");
    let both = ctx.clone().with_exclusions(list(
        &[format!("claude:{HIDDEN}"), format!("devin:{HIDDEN}")],
        &[],
    ));
    let claude_only = holding_ids(&ctx, &[HIDDEN]);
    let devin_only = holding_agent_ids(&ctx, Agent::Devin, &[HIDDEN]);
    index_all(&both);

    Connection::open(&ctx.roots.devin_sessions_db)
        .unwrap()
        .execute("DELETE FROM sessions WHERE id='devin-open'", [])
        .unwrap();
    assert_eq!(index_all(&ctx).data.unwrap().removed, 1);
    assert!(covers(&claude_only) && !covers(&devin_only));
    assert_eq!(
        session_ids(&claude_only, Agent::Claude).data.unwrap(),
        [SHOWN]
    );
    assert_eq!(
        session_ids(&devin_only, Agent::Devin).data.unwrap(),
        Vec::<String>::new()
    );
    assert!(covers(&devin_only));
}

#[test]
fn claude_subagent_drop_distrusts_only_its_listed_parent_id() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    claude(&ctx, SHOWN, "harmless");
    let subagent = claude_subagent(&ctx, HIDDEN, "agent-1", MARKER);
    index_all(&ctx);
    assert_eq!(holding(&ctx.index_dir, RARE).len(), 1);
    let both = holding_ids(&ctx, &[HIDDEN, "other-0004"]);
    let other_only = holding_ids(&ctx, &["other-0004"]);
    let hidden_only = holding_ids(&ctx, &[HIDDEN]);
    forge_record(&both);
    fs::remove_file(&subagent).unwrap();
    assert_eq!(index_all(&ctx).data.unwrap().removed, 1);
    assert!(covers(&other_only) && !covers(&hidden_only));
    assert_eq!(
        session_ids(&other_only, Agent::Claude).data.unwrap(),
        [SHOWN]
    );
    assert_eq!(
        session_ids(&hidden_only, Agent::Claude).data.unwrap(),
        [SHOWN]
    );
    assert_eq!(holding(&ctx.index_dir, RARE), Vec::<PathBuf>::new());
}

#[test]
fn cursor_subagent_drop_distrusts_its_listed_parent_id() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    place(&ctx, Agent::Cursor, SHOWN, "harmless");
    let subagent = ctx.roots.cursor_projects.join(format!(
        "app/agent-transcripts/{HIDDEN}/subagents/child-1.jsonl"
    ));
    write(
        &subagent,
        &lines(&[json!({"role":"user","message":{"content":[{"type":"text","text":MARKER}]}})]),
    );
    let meta = ctx
        .roots
        .cursor_chats
        .join(format!("hash/{HIDDEN}/meta.json"));
    write(
        &meta,
        &json!({"cwd":"/fixture/project","title":"Parent","createdAtMs":1_786_356_000_000_i64,"updatedAtMs":1_786_356_000_000_i64}).to_string(),
    );
    index_all(&ctx);
    assert_eq!(holding(&ctx.index_dir, RARE).len(), 1);
    let listing = holding_agent_ids(&ctx, Agent::Cursor, &[HIDDEN]);
    forge_record(&listing);
    fs::remove_file(&subagent).unwrap();
    assert_eq!(index_all(&ctx).data.unwrap().removed, 1);
    assert_eq!(session_ids(&listing, Agent::Cursor).data.unwrap(), [SHOWN]);
    assert_eq!(holding(&ctx.index_dir, RARE), Vec::<PathBuf>::new());
}

#[test]
fn a_dropped_source_with_a_stale_listed_session_id_is_cleared() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    place(&ctx, Agent::Pi, SHOWN, "harmless");
    let path = place(&ctx, Agent::Pi, HIDDEN, MARKER).files.remove(0);
    let neutral = ctx.roots.pi_sessions.join("neutral.jsonl");
    fs::rename(path, &neutral).unwrap();
    index_all(&ctx);
    assert_eq!(holding(&ctx.index_dir, RARE).len(), 1);
    Connection::open(ctx.index_dir.join(DATABASE))
        .unwrap()
        .execute(
            "UPDATE sources SET id='later',status='failed' WHERE source=?1",
            [neutral.to_string_lossy().as_ref()],
        )
        .unwrap();
    let listing = holding_agent_ids(&ctx, Agent::Pi, &[HIDDEN]);
    forge_record(&listing);
    fs::remove_file(&neutral).unwrap();
    assert_eq!(index_all(&ctx).data.unwrap().removed, 1);
    assert_eq!(session_ids(&listing, Agent::Pi).data.unwrap(), [SHOWN]);
    assert_eq!(holding(&ctx.index_dir, RARE), Vec::<PathBuf>::new());
}

#[test]
fn an_unlisted_drop_is_cleared_after_the_record_was_lost() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    claude(&ctx, SHOWN, "harmless");
    let gone = claude(&ctx, "unlisted-1", MARKER);
    let listing = holding_ids(&ctx, &[HIDDEN]);
    index_all(&listing);
    let mut index = IndexSession::open(&listing).unwrap();

    fs::remove_file(ctx.index_dir.join("exclusions.json")).unwrap();
    fs::remove_file(gone).unwrap();
    let refreshed = index
        .refresh(&BTreeSet::from([Agent::Claude]), &RefreshOptions::QUERY)
        .unwrap();
    assert!(!refreshed.incomplete);
    assert_eq!(refreshed.data.unwrap().removed, 1);
    drop(index);
    assert_eq!(holding(&ctx.index_dir, RARE), Vec::<PathBuf>::new());
    assert!(covers(&listing));
}

#[test]
fn forget_check_reports_clear_after_unlisted_delete_skips_rewrite() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    claude(&ctx, SHOWN, "harmless");
    let gone = claude(&ctx, "unlisted-1", "temporary");
    claude(&ctx, HIDDEN, MARKER);
    let listing = holding_ids(&ctx, &[HIDDEN]);
    index_all(&listing);

    fs::remove_file(gone).unwrap();
    assert_eq!(session_ids(&listing, Agent::Claude).data.unwrap(), [SHOWN]);
    assert!(tombstones(&ctx) > 0);
    let checked = forget_check(&listing, WAIT).unwrap();
    assert!(!checked.incomplete);
    assert_eq!(checked.data, Some(ForgetCheck::clear()));
}

#[test]
fn adding_an_id_entry_reuses_unaffected_rows_and_scrubs_the_listed_session() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    claude(&ctx, SHOWN, "harmless claude");
    claude(&ctx, HIDDEN, MARKER);
    place(&ctx, Agent::Codex, "codex-open", "harmless codex");
    place(&ctx, Agent::Pi, "pi-open", "harmless pi");
    place(&ctx, Agent::Pi, "pi-held", MARKER);
    place(&ctx, Agent::Opencode, "oc-open", "harmless opencode");
    place(&ctx, Agent::Devin, "devin-open", "harmless devin");
    place(&ctx, Agent::Antigravity, "agy-open", "harmless agy");

    let initial = holding_ids(&ctx, &["earlier-0001"]);
    let built = index_all(&initial);
    assert!(!built.incomplete, "{:?}", built.diagnostics);
    assert_eq!(built.data.unwrap().reparsed, 8);

    let grown = holding_ids(&ctx, &["earlier-0001", HIDDEN]);
    let forgotten = forget(&grown, &waiting(WAIT)).unwrap().data.unwrap();
    assert_eq!(forgotten.removed, 1);
    assert_eq!(
        forget_check(&grown, WAIT).unwrap().data,
        Some(ForgetCheck::clear())
    );

    let search_hit = hits(&grown, Agent::Claude, "harmless");
    assert!(!search_hit.incomplete, "{:?}", search_hit.diagnostics);
    assert_eq!(search_hit.data.unwrap(), [SHOWN]);
    assert_eq!(
        hits(&grown, Agent::Claude, "leakedword").data.unwrap(),
        Vec::<String>::new()
    );

    let tight = RefreshOptions {
        build: BuildPolicy::Limit {
            max_ms: 0,
            admission: Admission::PerAgent,
        },
        ..RefreshOptions::QUERY
    };
    let all_filter = Filter {
        scope: Scope::All,
        cwd: "/fixture/project".into(),
        ..Filter::default()
    };
    let listed = sessions(&grown, &all_filter, &tight).unwrap();
    assert!(!listed.incomplete, "{:?}", listed.diagnostics);
    let ids: BTreeSet<_> = listed
        .data
        .unwrap()
        .into_iter()
        .map(|s| s.key.reference())
        .collect();
    assert_eq!(
        ids,
        BTreeSet::from([
            format!("claude:{SHOWN}"),
            "codex:codex-open".into(),
            "pi:pi-open".into(),
            "pi:pi-held".into(),
            "opencode:oc-open".into(),
            "devin:devin-open".into(),
            "antigravity:agy-open".into(),
        ])
    );

    let grown_again = ctx.clone().with_exclusions(list(
        &[
            "claude:earlier-0001".into(),
            format!("claude:{HIDDEN}"),
            "pi:pi-held".into(),
        ],
        &[],
    ));
    let refreshed = index_all(&grown_again);
    assert!(!refreshed.incomplete, "{:?}", refreshed.diagnostics);
    let stats = refreshed.data.unwrap();
    assert_eq!((stats.reused, stats.reparsed, stats.removed), (6, 0, 0));
    assert_eq!(holding(&ctx.index_dir, RARE), Vec::<PathBuf>::new());
    assert_eq!(
        forget_check(&grown_again, WAIT).unwrap().data,
        Some(ForgetCheck::clear())
    );
}

#[test]
fn adding_a_path_entry_reuses_unaffected_rows_and_scrubs_the_listed_file() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    claude(&ctx, SHOWN, "harmless claude");
    let hidden_path = claude(&ctx, HIDDEN, MARKER);
    place(&ctx, Agent::Pi, "pi-open", "harmless pi");
    place(&ctx, Agent::Codex, "codex-open", "harmless codex");

    let initial = holding_ids(&ctx, &["earlier-0001"]);
    assert_eq!(index_all(&initial).data.unwrap().reparsed, 4);
    assert_eq!(holding(&ctx.index_dir, RARE).len(), 1);

    let grown = ctx
        .clone()
        .with_exclusions(list(&["claude:earlier-0001".into()], &[&hidden_path]));
    let refreshed = index_all(&grown);
    assert!(!refreshed.incomplete, "{:?}", refreshed.diagnostics);
    let stats = refreshed.data.unwrap();
    assert_eq!((stats.reused, stats.reparsed, stats.removed), (3, 0, 0));
    assert_eq!(session_ids(&grown, Agent::Claude).data.unwrap(), [SHOWN]);
    assert_eq!(
        hits(&grown, Agent::Claude, "leakedword").data.unwrap(),
        Vec::<String>::new()
    );
    assert_eq!(holding(&ctx.index_dir, RARE), Vec::<PathBuf>::new());
    assert_eq!(
        forget_check(&grown, WAIT).unwrap().data,
        Some(ForgetCheck::clear())
    );
}

#[test]
fn adding_a_codex_title_file_rereads_codex_without_excluded_titles_while_reusing_other_agents() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    claude(&ctx, SHOWN, "harmless claude");
    place(&ctx, Agent::Codex, SHOWN, "harmless codex");
    write(
        &ctx.roots.codex_session_index,
        &lines(&[json!({"id":SHOWN,"thread_name":MARKER,"updated_at":"2026-08-10T10:00:00Z"})]),
    );

    let initial = holding_ids(&ctx, &["earlier-0001"]);
    assert_eq!(index_all(&initial).data.unwrap().reparsed, 2);
    assert_eq!(holding(&ctx.index_dir, RARE).len(), 1);

    let titles = ctx.roots.codex_session_index.clone();
    let _locked = Locked::new(&titles);
    let grown = ctx
        .clone()
        .with_exclusions(list(&["claude:earlier-0001".into()], &[&titles]));
    let refreshed = index_all(&grown);
    assert!(!refreshed.incomplete, "{:?}", refreshed.diagnostics);
    let stats = refreshed.data.unwrap();
    assert_eq!((stats.reused, stats.reparsed), (1, 1));

    let codex_sessions = sessions(&grown, &everywhere(Agent::Codex), &RefreshOptions::QUERY)
        .unwrap()
        .data
        .unwrap();
    assert_eq!(codex_sessions.len(), 1);
    assert_eq!(codex_sessions[0].title.as_deref(), Some("harmless codex"));
    assert_eq!(holding(&ctx.index_dir, RARE), Vec::<PathBuf>::new());
    assert_eq!(
        forget_check(&grown, WAIT).unwrap().data,
        Some(ForgetCheck::clear())
    );
}

#[test]
fn adding_an_exclusion_rereads_partial_sessions_while_reusing_fresh_ones() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    claude(&ctx, SHOWN, "harmless fresh");
    let partial_path = ctx
        .roots
        .claude_projects
        .join("app-partial/partial-0001.jsonl");
    let valid_line = json!({"type":"user","sessionId":"partial-0001","uuid":"u1","cwd":"/fixture/project","timestamp":"2026-08-10T10:00:00Z","message":{"role":"user","content":"partial text"}});
    write(&partial_path, &format!("{valid_line}\nnot-json\n"));

    let initial = holding_ids(&ctx, &["earlier-0001"]);
    let built = index_all(&initial);
    assert!(built.incomplete);
    assert_eq!(built.data.unwrap().reparsed, 2);

    let grown = holding_ids(&ctx, &["earlier-0001", HIDDEN]);
    let refreshed = index_all(&grown);
    assert!(refreshed.incomplete);
    let stats = refreshed.data.unwrap();
    assert_eq!((stats.reused, stats.reparsed), (1, 1));
}

#[test]
fn sources_and_run_diagnostics_with_excluded_paths_are_scrubbed() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    claude(&ctx, SHOWN, "harmless fresh");
    let summaries = support::antigravity_summary(&ctx);
    support::antigravity_native(&ctx, &summaries, "agy-1", "antigravity body", None, None);
    summaries
        .execute(
            "UPDATE conversation_summaries SET workspace_uris='[]' WHERE conversation_id='agy-1'",
            [],
        )
        .unwrap();
    drop(summaries);
    let history = ctx.roots.antigravity_data.join("history.jsonl");
    let target = dir.path().join("external-history.jsonl");
    write(&target, "");
    std::os::unix::fs::symlink(&target, &history).unwrap();

    let first = index_all(&ctx);
    assert!(first.incomplete);
    assert_eq!(first.data.unwrap().reparsed, 2);

    let listing = ctx.clone().with_exclusions(list(&[], &[&history]));
    assert_eq!(
        forget_check(&listing, WAIT).unwrap().data,
        Some(ForgetCheck::holds(1))
    );
    let forgotten = forget(&listing, &waiting(WAIT)).unwrap().data.unwrap();
    assert_eq!(forgotten.removed, 1);
    assert_eq!(
        forget_check(&listing, WAIT).unwrap().data,
        Some(ForgetCheck::clear())
    );
    let after = index_all(&listing);
    assert!(!after.incomplete, "{:?}", after.diagnostics);
    let stats = after.data.unwrap();
    assert_eq!((stats.reused, stats.reparsed), (1, 1));

    let real_dir = dir.path().join("real-db");
    let alias_dir = dir.path().join("alias-db");
    fs::create_dir_all(&real_dir).unwrap();
    let real_db = real_dir.join("opencode.db");
    write(&real_db, "");
    std::os::unix::fs::symlink(&real_dir, &alias_dir).unwrap();
    let aliased_source = format!(
        "{}#session=oc-diag-1",
        alias_dir.join("opencode.db").display()
    );
    let db = Connection::open(ctx.index_dir.join(DATABASE)).unwrap();
    let diag_json = serde_json::to_string(&vec![slimetrail::Diagnostic {
        agent: Some(Agent::Opencode),
        source: Some(aliased_source),
        code: "source_unavailable".into(),
        message: "database could not be read".into(),
    }])
    .unwrap();
    db.execute(
        "UPDATE sources SET diagnostics=?1 WHERE id=?2",
        params![diag_json, SHOWN],
    )
    .unwrap();
    db.execute(
        "UPDATE refresh_runs SET diagnostics=?1 WHERE agent='claude'",
        [&diag_json],
    )
    .unwrap();
    drop(db);

    let exclude_real = ctx.with_exclusions(list(&[], &[&real_db]));
    assert_eq!(
        forget_check(&exclude_real, WAIT).unwrap().data,
        Some(ForgetCheck::holds(1))
    );
    let purged = forget(&exclude_real, &waiting(WAIT)).unwrap().data.unwrap();
    assert_eq!(purged.removed, 1);
    assert_eq!(
        forget_check(&exclude_real, WAIT).unwrap().data,
        Some(ForgetCheck::clear())
    );
    let remaining: String = Connection::open(exclude_real.index_dir.join(DATABASE))
        .unwrap()
        .query_row(
            "SELECT diagnostics FROM refresh_runs WHERE agent='claude'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(remaining, "[]");
}

#[test]
fn antigravity_native_root_is_dropped_and_scrubbed_while_unrelated_is_reused() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    let summaries = support::antigravity_summary(&ctx);
    support::antigravity_native(&ctx, &summaries, "visible", "harmless visible", None, None);
    let root_blob = support::proto_bytes(5, "top");
    support::antigravity_native(
        &ctx,
        &summaries,
        "root-child",
        MARKER,
        None,
        Some(&root_blob),
    );
    drop(summaries);
    assert_eq!(index_all(&ctx).data.unwrap().reparsed, 2);
    assert_eq!(holding(&ctx.index_dir, RARE).len(), 1);

    let listing = holding_agent_ids(&ctx, Agent::Antigravity, &["top"]);
    let refreshed = index_all(&listing);
    assert!(!refreshed.incomplete, "{:?}", refreshed.diagnostics);
    let stats = refreshed.data.unwrap();
    assert_eq!((stats.reused, stats.reparsed, stats.removed), (1, 0, 1));
    assert_eq!(
        session_ids(&listing, Agent::Antigravity).data.unwrap(),
        ["visible"]
    );
    assert_eq!(holding(&ctx.index_dir, RARE), Vec::<PathBuf>::new());
    assert_eq!(
        forget_check(&listing, WAIT).unwrap().data,
        Some(ForgetCheck::clear())
    );
}

#[test]
fn antigravity_native_parent_hidden_by_path_is_scrubbed_and_reread_while_visible_parent_is_reused()
{
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    let summaries = support::antigravity_summary(&ctx);
    support::antigravity_native(&ctx, &summaries, "visible", "harmless visible", None, None);
    let visible_parent_blob = support::proto_bytes(6, "visible");
    support::antigravity_native(
        &ctx,
        &summaries,
        "visible-child",
        "visible child body",
        None,
        Some(&visible_parent_blob),
    );
    let parent_db = support::antigravity_native(&ctx, &summaries, "parent-1", MARKER, None, None);
    let parent_blob = support::proto_bytes(6, "parent-1");
    support::antigravity_native(
        &ctx,
        &summaries,
        "child-1",
        "child body",
        None,
        Some(&parent_blob),
    );
    drop(summaries);
    assert_eq!(index_all(&ctx).data.unwrap().reparsed, 4);
    assert_eq!(holding(&ctx.index_dir, RARE).len(), 1);

    let listing = ctx.with_exclusions(list(&[], &[&parent_db]));
    assert_eq!(
        forget_check(&listing, WAIT).unwrap().data,
        Some(ForgetCheck::holds(2))
    );
    let forgotten = forget(&listing, &waiting(WAIT)).unwrap().data.unwrap();
    assert_eq!(forgotten.removed, 2);
    assert_eq!(
        forget_check(&listing, WAIT).unwrap().data,
        Some(ForgetCheck::clear())
    );
    assert_eq!(holding(&listing.index_dir, RARE), Vec::<PathBuf>::new());
    let db_bytes = fs::read(listing.index_dir.join(DATABASE)).unwrap();
    assert!(
        !db_bytes
            .windows(b"parent-1".len())
            .any(|w| w == b"parent-1")
    );

    let refreshed = index_all(&listing);
    assert!(!refreshed.incomplete, "{:?}", refreshed.diagnostics);
    let stats = refreshed.data.unwrap();
    assert_eq!((stats.reused, stats.reparsed), (2, 1));
    let listed = sessions(
        &listing,
        &everywhere(Agent::Antigravity),
        &RefreshOptions::QUERY,
    )
    .unwrap()
    .data
    .unwrap();
    let after_child = listed.iter().find(|s| s.key.id == "child-1").unwrap();
    assert_eq!(after_child.parent, None);
    let after_visible_child = listed.iter().find(|s| s.key.id == "visible-child").unwrap();
    assert_eq!(
        after_visible_child.parent,
        Some(key(Agent::Antigravity, "visible"))
    );
    assert_eq!(
        listed
            .iter()
            .map(|s| s.key.id.as_str())
            .collect::<BTreeSet<_>>(),
        BTreeSet::from(["child-1", "visible", "visible-child"])
    );
}

#[test]
fn antigravity_lineage_error_refuses_cross_policy_reuse_across_exact_live_and_refresh() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    let summaries = support::antigravity_summary(&ctx);
    support::antigravity_native(&ctx, &summaries, "visible", "harmless visible", None, None);
    support::antigravity_native(&ctx, &summaries, "broken-child", MARKER, Some("mid"), None);
    drop(summaries);
    assert_eq!(index_all(&ctx).data.unwrap().reparsed, 2);

    let mid_db = ctx.roots.antigravity_data.join("conversations/mid.db");
    write(&mid_db, "not a sqlite database");
    let listing = holding_agent_ids(&ctx, Agent::Antigravity, &["top"]);

    let mut emitted = Vec::new();
    let read_before_refresh = entries(
        &listing,
        &key(Agent::Antigravity, "broken-child"),
        &RefreshOptions::QUERY,
        &mut |entry| {
            emitted.push(entry.text);
            Ok(())
        },
    )
    .unwrap();
    assert!(read_before_refresh.incomplete);
    assert_eq!(emitted, Vec::<String>::new());

    let searched_before_refresh = hits(&listing, Agent::Antigravity, "leakedword");
    assert!(searched_before_refresh.incomplete);
    assert_eq!(searched_before_refresh.data.unwrap(), Vec::<String>::new());

    let refreshed = index_all(&listing);
    assert!(refreshed.incomplete);
    assert_eq!(refreshed.data.unwrap().reused, 0);
}

#[test]
fn cross_policy_live_search_exact_entries_and_append_resume_reuse_unaffected_rows() {
    struct RefreshSpy(std::sync::Mutex<BTreeSet<Agent>>);
    impl Observer for RefreshSpy {
        fn observe(&self, _event: RefreshEvent) {}
        fn search_needs_refresh(&self, _ctx: &Context, agents: &BTreeSet<Agent>) {
            self.0.lock().unwrap().extend(agents.iter().copied());
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    let shown_path = claude(&ctx, SHOWN, "harmless initial");
    claude(&ctx, HIDDEN, MARKER);

    let initial = holding_ids(&ctx, &["earlier-0001"]);
    assert_eq!(index_all(&initial).data.unwrap().reparsed, 2);

    let grown = holding_ids(&ctx, &["earlier-0001", HIDDEN]);
    assert_eq!(
        forget(&grown, &waiting(WAIT))
            .unwrap()
            .data
            .unwrap()
            .removed,
        1
    );

    let spy = RefreshSpy(std::sync::Mutex::new(BTreeSet::new()));
    let query_with_spy = RefreshOptions {
        observer: Some(&spy),
        ..RefreshOptions::QUERY
    };
    let live = search(
        &grown,
        &support::search_options("harmless", everywhere(Agent::Claude)),
        &query_with_spy,
    )
    .unwrap();
    assert!(!live.incomplete, "{:?}", live.diagnostics);
    assert_eq!(
        live.data
            .unwrap()
            .results
            .into_iter()
            .map(|h| h.session.key.id)
            .collect::<Vec<_>>(),
        [SHOWN]
    );
    assert!(spy.0.lock().unwrap().is_empty());

    let mut read_before_append = Vec::new();
    let exact_before = entries(
        &grown,
        &key(Agent::Claude, SHOWN),
        &RefreshOptions::QUERY,
        &mut |entry| {
            read_before_append.push(entry.text);
            Ok(())
        },
    )
    .unwrap();
    assert!(!exact_before.incomplete, "{:?}", exact_before.diagnostics);
    assert_eq!(read_before_append, ["harmless initial"]);

    let appended_line = json!({
        "type": "user",
        "sessionId": SHOWN,
        "uuid": "u2",
        "cwd": "/fixture/project",
        "timestamp": "2026-08-10T10:05:00Z",
        "message": {"role": "user", "content": "appended crosspolicy phrase"}
    });
    let existing = fs::read_to_string(&shown_path).unwrap();
    fs::write(&shown_path, format!("{existing}{appended_line}\n")).unwrap();

    let mut read_after_append = Vec::new();
    let exact_after = entries(
        &grown,
        &key(Agent::Claude, SHOWN),
        &RefreshOptions::QUERY,
        &mut |entry| {
            read_after_append.push(entry.text);
            Ok(())
        },
    )
    .unwrap();
    assert!(!exact_after.incomplete, "{:?}", exact_after.diagnostics);
    assert_eq!(
        read_after_append,
        ["harmless initial", "appended crosspolicy phrase"]
    );

    let live_after_append = hits(&grown, Agent::Claude, "crosspolicy");
    assert!(
        !live_after_append.incomplete,
        "{:?}",
        live_after_append.diagnostics
    );
    assert_eq!(live_after_append.data.unwrap(), [SHOWN]);

    let refreshed = index_all(&grown);
    assert!(!refreshed.incomplete, "{:?}", refreshed.diagnostics);
    assert_eq!(refreshed.data.unwrap().reparsed, 1);
    assert_eq!(
        hits(&grown, Agent::Claude, "crosspolicy").data.unwrap(),
        [SHOWN]
    );
}

#[test]
fn removing_an_exclusion_or_retargeting_a_symlink_forces_a_reread() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    claude(&ctx, SHOWN, "harmless");

    let two = holding_ids(&ctx, &["held-1", "held-2"]);
    assert_eq!(index_all(&two).data.unwrap().reparsed, 1);

    let one = holding_ids(&ctx, &["held-1"]);
    let removed = index_all(&one).data.unwrap();
    assert_eq!((removed.reused, removed.reparsed), (0, 1));

    let folder_a = dir.path().join("folder-a");
    let folder_b = dir.path().join("folder-b");
    fs::create_dir_all(&folder_a).unwrap();
    fs::create_dir_all(&folder_b).unwrap();
    let alias = dir.path().join("alias");
    std::os::unix::fs::symlink(&folder_a, &alias).unwrap();

    let via_alias = ctx.clone().with_exclusions(list(&[], &[&alias]));
    assert_eq!(index_all(&via_alias).data.unwrap().reparsed, 1);

    let intact_alias_plus_id = ctx
        .clone()
        .with_exclusions(list(&["claude:extra-held".into()], &[&alias]));
    let kept = index_all(&intact_alias_plus_id).data.unwrap();
    assert_eq!((kept.reused, kept.reparsed), (1, 0));

    fs::remove_file(&alias).unwrap();
    std::os::unix::fs::symlink(&folder_b, &alias).unwrap();
    let direct_target = ctx.with_exclusions(list(&["claude:extra-held".into()], &[&folder_a]));
    let retargeted = index_all(&direct_target).data.unwrap();
    assert_eq!((retargeted.reused, retargeted.reparsed), (0, 1));
}

#[test]
fn policy_pruning_keeps_in_use_preimages_across_agents_namespaces_and_forget() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    claude(&ctx, SHOWN, "harmless claude");
    place(&ctx, Agent::Pi, "pi-open", "harmless pi");
    let mut other = support::context(&dir.path().join("other-home"));
    other.index_dir.clone_from(&ctx.index_dir);
    claude(&other, "other-shown", "other harmless");

    let list_one = holding_ids(&ctx, &["held-1"]);
    let other_one = other
        .clone()
        .with_exclusions(list(&["claude:held-1".into()], &[]));
    assert_eq!(index_all(&list_one).data.unwrap().reparsed, 2);
    assert_eq!(index_all(&other_one).data.unwrap().reparsed, 1);

    let db_path = ctx.index_dir.join(DATABASE);
    let policy_count = || -> i64 {
        Connection::open(&db_path)
            .unwrap()
            .query_row("SELECT count(*) FROM policies", [], |r| r.get(0))
            .unwrap()
    };

    let list_two = holding_ids(&ctx, &["held-1", "held-2"]);
    let other_two = other
        .clone()
        .with_exclusions(list(&["claude:held-1".into(), "claude:held-2".into()], &[]));

    let claude_only = refresh(
        &list_two,
        &BTreeSet::from([Agent::Claude]),
        &RefreshOptions::FULL,
    )
    .unwrap()
    .data
    .unwrap();
    assert_eq!((claude_only.reused, claude_only.reparsed), (1, 0));
    assert_eq!(policy_count(), 2);

    let pi_only = refresh(
        &list_two,
        &BTreeSet::from([Agent::Pi]),
        &RefreshOptions::FULL,
    )
    .unwrap()
    .data
    .unwrap();
    assert_eq!((pi_only.reused, pi_only.reparsed), (1, 0));
    assert_eq!(policy_count(), 2);

    let other_refreshed = refresh(
        &other_two,
        &BTreeSet::from([Agent::Claude]),
        &RefreshOptions::FULL,
    )
    .unwrap()
    .data
    .unwrap();
    assert_eq!((other_refreshed.reused, other_refreshed.reparsed), (1, 0));
    assert_eq!(policy_count(), 1);

    let list_three = holding_ids(&ctx, &["held-1", "held-2", "held-3"]);
    assert_eq!(
        refresh(
            &list_three,
            &BTreeSet::from([Agent::Claude]),
            &RefreshOptions::FULL,
        )
        .unwrap()
        .data
        .unwrap()
        .reused,
        1
    );
    assert_eq!(policy_count(), 2);

    let forget_remaining = ctx.with_exclusions(list(
        &[
            "claude:held-1".into(),
            "claude:held-2".into(),
            "claude:held-3".into(),
            "pi:pi-open".into(),
            "claude:other-shown".into(),
        ],
        &[],
    ));
    let forgotten = forget(&forget_remaining, &waiting(WAIT))
        .unwrap()
        .data
        .unwrap();
    assert_eq!(forgotten.removed, 2);
    assert_eq!(policy_count(), 1);
}

#[test]
fn mixed_version_060_indexes_and_tampered_policies_stay_safe() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    claude(&ctx, SHOWN, "harmless claude");

    let list_one = holding_ids(&ctx, &["held-1"]);
    assert_eq!(index_all(&list_one).data.unwrap().reparsed, 1);

    let db_path = ctx.index_dir.join(DATABASE);
    Connection::open(&db_path)
        .unwrap()
        .execute("DROP TABLE policies", [])
        .unwrap();

    let ro_hits = hits(&list_one, Agent::Claude, "harmless");
    assert!(!ro_hits.incomplete, "{:?}", ro_hits.diagnostics);
    assert_eq!(ro_hits.data.unwrap(), [SHOWN]);

    let old_hash = "1".repeat(64);
    Connection::open(&db_path)
        .unwrap()
        .execute(
            "UPDATE sources SET policy=?1 WHERE id=?2",
            params![old_hash, SHOWN],
        )
        .unwrap();
    let ro_cross = hits(&list_one, Agent::Claude, "harmless");
    assert!(!ro_cross.incomplete, "{:?}", ro_cross.diagnostics);
    assert_eq!(ro_cross.data.unwrap(), [SHOWN]);
    assert_eq!(index_all(&list_one).data.unwrap().reparsed, 1);
    Connection::open(&db_path)
        .unwrap()
        .execute("DROP TABLE policies", [])
        .unwrap();

    let list_two = holding_ids(&ctx, &["held-1", "held-2"]);
    let upgraded = refresh(
        &list_two,
        &BTreeSet::from([Agent::Claude]),
        &RefreshOptions::FULL,
    )
    .unwrap()
    .data
    .unwrap();
    assert_eq!((upgraded.reused, upgraded.reparsed), (1, 0));

    let fake_060_policy = "0".repeat(64);
    Connection::open(&db_path)
        .unwrap()
        .execute(
            "UPDATE sources SET policy=?1 WHERE id=?2",
            params![fake_060_policy, SHOWN],
        )
        .unwrap();
    let list_three = holding_ids(&ctx, &["held-1", "held-2", "held-3"]);
    let after_060_write = refresh(
        &list_three,
        &BTreeSet::from([Agent::Claude]),
        &RefreshOptions::FULL,
    )
    .unwrap()
    .data
    .unwrap();
    assert_eq!((after_060_write.reused, after_060_write.reparsed), (0, 1));

    Connection::open(&db_path)
        .unwrap()
        .execute(
            "UPDATE policies SET exclusions=?1",
            [serde_json::to_string(&Exclusions::default()).unwrap()],
        )
        .unwrap();
    let list_four = holding_ids(&ctx, &["held-1", "held-2", "held-3", "held-4"]);
    let tampered = refresh(
        &list_four,
        &BTreeSet::from([Agent::Claude]),
        &RefreshOptions::FULL,
    )
    .unwrap()
    .data
    .unwrap();
    assert_eq!((tampered.reused, tampered.reparsed), (0, 1));
}

#[test]
fn dropping_a_large_unrelated_session_with_path_entries_skips_rewrite_and_leaves_no_bytes() {
    for path_only in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let ctx = support::context(dir.path());
        let excluded_path = claude(&ctx, HIDDEN, MARKER);
        let removed_rare: &[u8] = "\u{2E0F}".as_bytes();
        let pi_rare: &[u8] = "\u{2E10}".as_bytes();

        for i in 0..8 {
            claude(
                &ctx,
                &format!("keep-{i}"),
                &format!("harmless {i} {}", varied(i + 10)),
            );
        }
        let large_body = format!(
            "droppedlarge \u{2E0F} {} {} droppedlarge \u{2E0F}",
            "L".repeat(80_000),
            varied(1)
        );
        let large_path = claude(&ctx, "large-drop", &large_body);
        let pi_path = place(&ctx, Agent::Pi, "pi-drop", "pidropped \u{2E10}")
            .files
            .remove(0);
        let quarantine = dir.path().join("quarantine/moved.jsonl");
        let exclusions = if path_only {
            list(&[], &[&excluded_path, &quarantine])
        } else {
            list(&[format!("claude:{HIDDEN}")], &[&quarantine])
        };
        let listing = ctx.clone().with_exclusions(exclusions);

        let built = index_all(&listing);
        assert!(
            !built.incomplete,
            "path_only={path_only}: {:?}",
            built.diagnostics
        );
        assert_eq!(holding(&ctx.index_dir, RARE), Vec::<PathBuf>::new());
        assert_eq!(holding(&ctx.index_dir, removed_rare).len(), 1);
        assert_eq!(holding(&ctx.index_dir, pi_rare).len(), 1);

        let store = Connection::open(ctx.index_dir.join(DATABASE)).unwrap();
        store
            .execute_batch(
                "INSERT INTO search_fts(search_fts,rank) VALUES('usermerge',2); INSERT INTO search_fts(search_fts,rank) VALUES('merge',1);",
            )
            .unwrap();
        drop(store);
        let before = identity(&ctx);

        fs::remove_file(&large_path).unwrap();
        fs::remove_file(&pi_path).unwrap();
        let refreshed = index_all(&listing);
        assert!(
            !refreshed.incomplete,
            "path_only={path_only}: {:?}",
            refreshed.diagnostics
        );
        assert_eq!(refreshed.data.unwrap().removed, 2);
        assert_eq!(identity(&ctx), before, "path_only={path_only}");

        for needle in [
            RARE,
            b"leakedword".as_slice(),
            removed_rare,
            b"droppedlarge".as_slice(),
            pi_rare,
            b"pidropped".as_slice(),
        ] {
            assert_eq!(
                holding(&ctx.index_dir, needle),
                Vec::<PathBuf>::new(),
                "path_only={path_only}"
            );
        }
        let mut kept = session_ids(&listing, Agent::Claude).data.unwrap();
        kept.sort();
        let expected_kept: Vec<String> = (0..8).map(|i| format!("keep-{i}")).collect();
        assert_eq!(kept, expected_kept, "path_only={path_only}");
        assert_eq!(
            hits(&listing, Agent::Claude, "harmless 0").data.unwrap(),
            ["keep-0"],
            "path_only={path_only}"
        );

        let wal = ctx.index_dir.join(format!("{DATABASE}-wal"));
        assert!(
            !wal.exists() || fs::metadata(&wal).unwrap().len() == 0,
            "path_only={path_only}: WAL should be truncated"
        );
        let freelist: i64 = Connection::open(ctx.index_dir.join(DATABASE))
            .unwrap()
            .query_row("PRAGMA freelist_count", [], |r| r.get(0))
            .unwrap();
        assert_eq!(freelist, 0, "path_only={path_only}");
        assert_eq!(
            forget_check(&listing, WAIT).unwrap().data,
            Some(ForgetCheck::clear()),
            "path_only={path_only}"
        );
        IndexSession::open(&listing)
            .unwrap()
            .verify_integrity()
            .unwrap();
    }
}

#[test]
fn path_entry_drop_with_busy_wal_stays_uncleared_until_recovered_then_cleans_in_place() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    claude(&ctx, SHOWN, "harmless");
    let excluded_path = claude(&ctx, HIDDEN, MARKER);
    let removed_rare: &[u8] = "\u{2E0F}".as_bytes();
    let next_rare: &[u8] = "\u{2E10}".as_bytes();
    let large_path = claude(
        &ctx,
        "large-drop",
        &format!("interruptedlarge \u{2E0F} {}", "Q".repeat(60_000)),
    );
    let next_path = claude(&ctx, "next-drop", "seconddrop \u{2E10}");
    let listing = ctx
        .clone()
        .with_exclusions(list(&[], &[&excluded_path, &dir.path().join("quarantine")]));
    index_all(&listing);
    assert_eq!(holding(&ctx.index_dir, removed_rare).len(), 1);
    assert_eq!(holding(&ctx.index_dir, RARE), Vec::<PathBuf>::new());
    let before = identity(&ctx);

    let external = Connection::open(ctx.index_dir.join(DATABASE)).unwrap();
    external
        .execute_batch("BEGIN; SELECT count(*) FROM settings;")
        .unwrap();

    fs::remove_file(&large_path).unwrap();
    let error = refresh(
        &listing,
        &BTreeSet::from([Agent::Claude]),
        &RefreshOptions::FULL,
    )
    .unwrap_err();
    assert!(matches!(error, Error::ExclusionsBusy), "{error}");
    assert!(!ctx.index_dir.join("exclusions.json").exists());
    assert_eq!(
        forget_check(&listing, Duration::from_millis(50))
            .unwrap()
            .data,
        Some(ForgetCheck::not_checked(ForgetCheckReason::IndexBusy))
    );

    drop(external);
    assert_eq!(
        forget_check(&listing, WAIT).unwrap().data,
        Some(ForgetCheck::not_checked(ForgetCheckReason::NotCleared))
    );

    let recovered = index_all(&listing);
    assert!(!recovered.incomplete, "{:?}", recovered.diagnostics);
    assert_eq!(identity(&ctx), before);
    for needle in [
        RARE,
        b"leakedword".as_slice(),
        removed_rare,
        b"interruptedlarge".as_slice(),
    ] {
        assert_eq!(holding(&ctx.index_dir, needle), Vec::<PathBuf>::new());
    }
    assert_eq!(
        forget_check(&listing, WAIT).unwrap().data,
        Some(ForgetCheck::clear())
    );

    fs::remove_file(&next_path).unwrap();
    let second = index_all(&listing);
    assert!(!second.incomplete, "{:?}", second.diagnostics);
    assert_eq!(identity(&ctx), before);
    assert_eq!(holding(&ctx.index_dir, next_rare), Vec::<PathBuf>::new());
    assert_eq!(session_ids(&listing, Agent::Claude).data.unwrap(), [SHOWN]);
}

#[test]
fn path_entry_drop_fails_when_fts_docsize_holds_an_orphaned_row() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    claude(&ctx, SHOWN, "harmless");
    let gone = claude(&ctx, "unlisted-1", "temporary");
    let listing = ctx
        .clone()
        .with_exclusions(list(&[], &[&dir.path().join("quarantine")]));
    index_all(&listing);

    // Fewer than 3 chars emits zero trigram postings in fts5vocab, isolating search_fts_docsize.
    Connection::open(ctx.index_dir.join(DATABASE))
        .unwrap()
        .execute(
            "INSERT INTO search_fts(rowid,folded) VALUES(999999,'ab')",
            [],
        )
        .unwrap();
    fs::remove_file(&gone).unwrap();

    let error = refresh(
        &listing,
        &BTreeSet::from([Agent::Claude]),
        &RefreshOptions::FULL,
    )
    .unwrap_err();
    assert!(matches!(error, Error::ExclusionsRemain), "{error}");
    assert!(!ctx.index_dir.join("exclusions.json").exists());
}

#[test]
fn index_written_by_older_fast_build_rewrites_once_on_path_drop_then_cleans_in_place() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    claude(&ctx, SHOWN, "harmless");
    let fast_rare: &[u8] = "\u{2E0F}".as_bytes();
    let drop_specs = [
        ("drop-1", "dropone \u{2E10}", "\u{2E10}".as_bytes(), "A"),
        ("drop-2", "droptwo \u{2E11}", "\u{2E11}".as_bytes(), "B"),
        ("drop-3", "dropthree \u{2E12}", "\u{2E12}".as_bytes(), "C"),
        ("drop-4", "dropfour \u{2E13}", "\u{2E13}".as_bytes(), "D"),
        ("drop-5", "dropfive \u{2E14}", "\u{2E14}".as_bytes(), "E"),
        ("drop-6", "dropsix \u{2E15}", "\u{2E15}".as_bytes(), "F"),
    ];
    let fast_leaked = claude(&ctx, "fast-leaked", &"secretfast\u{2E0F}".repeat(3000));
    let drop_paths: Vec<PathBuf> = drop_specs
        .iter()
        .map(|(id, tag, _, fill)| claude(&ctx, id, &format!("{tag} {}", fill.repeat(30_000))))
        .collect();
    let listing = ctx
        .clone()
        .with_exclusions(list(&[], &[&dir.path().join("quarantine")]));
    index_all(&listing);

    let db_path = ctx.index_dir.join(DATABASE);
    let drop_and_check = |path: &Path, rare: &[u8], expect_rewrite: bool| -> u64 {
        let before = identity(&ctx);
        fs::remove_file(path).unwrap();
        let res = index_all(&listing);
        assert!(!res.incomplete, "{:?}", res.diagnostics);
        let after = identity(&ctx);
        if expect_rewrite {
            assert_ne!(after, before);
        } else {
            assert_eq!(after, before);
        }
        assert_eq!(holding(&ctx.index_dir, rare), Vec::<PathBuf>::new());
        after
    };

    fs::remove_file(&fast_leaked).unwrap();
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch("PRAGMA foreign_keys=ON; PRAGMA secure_delete=FAST;")
            .unwrap();
        conn.execute("DELETE FROM sources WHERE id='fast-leaked'", [])
            .unwrap();
        let pad = "harmless".repeat(560);
        conn.execute(
            "UPDATE entries SET text=?1 WHERE id=?2",
            params![pad, SHOWN],
        )
        .unwrap();
        conn.execute_batch(
            "INSERT INTO search_fts(search_fts) VALUES('optimize');
             DROP TRIGGER IF EXISTS secure_writes_rebuild;
             DROP TRIGGER IF EXISTS secure_writes_guard;
             DROP TABLE secure_writes;
             UPDATE settings SET refresh_seq=refresh_seq+1 WHERE id=1;
             PRAGMA incremental_vacuum;
             PRAGMA wal_checkpoint(TRUNCATE);",
        )
        .unwrap();
    }
    forge_record(&listing);
    assert_eq!(holding(&ctx.index_dir, fast_rare).len(), 1);

    drop_and_check(&drop_paths[0], drop_specs[0].2, true);
    assert_eq!(holding(&ctx.index_dir, fast_rare), Vec::<PathBuf>::new());
    drop_and_check(&drop_paths[1], drop_specs[1].2, false);

    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute(
            "UPDATE settings SET refresh_seq=refresh_seq+1 WHERE id=1",
            [],
        )
        .unwrap();
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
    }
    forge_record(&listing);
    claude(&ctx, "harmless-after-rollback", "ordinary");
    index_all(&listing);

    drop_and_check(&drop_paths[2], drop_specs[2].2, true);
    drop_and_check(&drop_paths[3], drop_specs[3].2, false);

    // Simulate an older FAST build finishing rebuild_documents (clearing coverage_pending)
    // and exiting before begin_run advances refresh_seq.
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "UPDATE settings SET coverage_pending='full' WHERE id=1;
             UPDATE settings SET coverage='full', coverage_pending=NULL WHERE id=1;
             PRAGMA wal_checkpoint(TRUNCATE);",
        )
        .unwrap();
    }
    drop_and_check(&drop_paths[4], drop_specs[4].2, true);
    drop_and_check(&drop_paths[5], drop_specs[5].2, false);
}

#[test]
fn path_entry_drop_clears_run_diagnostics_that_mention_an_exclusion() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    claude(&ctx, SHOWN, "harmless");
    let drop_clean = claude(&ctx, "drop-clean", "one \u{2E0F}");
    let drop_msg = claude(&ctx, "drop-msg", "two \u{2E10}");
    let drop_src = claude(&ctx, "drop-src", "three \u{2E11}");
    let quarantine = dir.path().join("quarantine/moved.jsonl");
    let listing = ctx
        .clone()
        .with_exclusions(list(&[format!("claude:{HIDDEN}")], &[&quarantine]));
    index_all(&listing);

    let set_pi_diag = |diag: Diagnostic| {
        let conn = Connection::open(ctx.index_dir.join(DATABASE)).unwrap();
        conn.execute_batch("PRAGMA secure_delete=ON").unwrap();
        conn.execute(
            "UPDATE refresh_runs SET diagnostics=?1 WHERE agent='pi'",
            [serde_json::to_string(&vec![diag]).unwrap()],
        )
        .unwrap();
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
    };
    let pi_diag = || -> Vec<Diagnostic> {
        let raw: String = Connection::open(ctx.index_dir.join(DATABASE))
            .unwrap()
            .query_row(
                "SELECT diagnostics FROM refresh_runs WHERE agent='pi'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        serde_json::from_str(&raw).unwrap()
    };

    let harmless = Diagnostic {
        agent: Some(Agent::Pi),
        source: Some("/fixture/ordinary.jsonl".into()),
        code: "source_unavailable".into(),
        message: "ordinary warning".into(),
    };
    set_pi_diag(harmless.clone());
    let before = identity(&ctx);
    fs::remove_file(&drop_clean).unwrap();
    refresh(
        &listing,
        &BTreeSet::from([Agent::Claude]),
        &RefreshOptions::FULL,
    )
    .unwrap();
    assert_eq!(identity(&ctx), before);
    assert_eq!(pi_diag(), [harmless]);

    set_pi_diag(Diagnostic {
        agent: Some(Agent::Pi),
        source: Some("/fixture/ordinary.jsonl".into()),
        code: "source_unavailable".into(),
        message: format!("could not read {HIDDEN}"),
    });
    fs::remove_file(&drop_msg).unwrap();
    refresh(
        &listing,
        &BTreeSet::from([Agent::Claude]),
        &RefreshOptions::FULL,
    )
    .unwrap();
    assert_eq!(identity(&ctx), before);
    assert_eq!(pi_diag(), Vec::<Diagnostic>::new());
    assert_eq!(
        holding(&ctx.index_dir, b"could not read"),
        Vec::<PathBuf>::new()
    );

    set_pi_diag(Diagnostic {
        agent: Some(Agent::Pi),
        source: Some(format!("{}#session=s1", quarantine.display())),
        code: "source_unavailable".into(),
        message: "ordinary".into(),
    });
    fs::remove_file(&drop_src).unwrap();
    refresh(
        &listing,
        &BTreeSet::from([Agent::Claude]),
        &RefreshOptions::FULL,
    )
    .unwrap();
    assert_eq!(identity(&ctx), before);
    assert_eq!(pi_diag(), Vec::<Diagnostic>::new());
    assert_eq!(
        holding(&ctx.index_dir, b"#session=s1"),
        Vec::<PathBuf>::new()
    );
}

#[test]
fn ambiguous_drops_under_path_lists_are_cleared() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    claude(&ctx, SHOWN, "harmless");
    let target = dir.path().join("quarantine/secret.jsonl");
    write(
        &target,
        &lines(&[
            json!({"type":"user","sessionId":"secret-id","uuid":"u1","cwd":"/fixture/project","timestamp":"2026-08-10T10:00:00Z","message":{"role":"user","content":"excluded"}}),
        ]),
    );
    let alias = ctx.roots.claude_projects.join("app/alias.jsonl");
    write(
        &alias,
        &lines(&[
            json!({"type":"user","sessionId":"alias-1","uuid":"u1","cwd":"/fixture/project","timestamp":"2026-08-10T10:00:00Z","message":{"role":"user","content":MARKER}}),
        ]),
    );
    let path_only = ctx.clone().with_exclusions(list(&[], &[&target]));
    index_all(&path_only);

    fs::remove_file(&alias).unwrap();
    std::os::unix::fs::symlink(&target, &alias).unwrap();
    assert_eq!(
        session_ids(&path_only, Agent::Claude).data.unwrap(),
        [SHOWN]
    );
    assert_eq!(holding(&ctx.index_dir, RARE), Vec::<PathBuf>::new());

    place(&ctx, Agent::Devin, "devin-drop", MARKER);
    let mixed_devin = ctx
        .clone()
        .with_exclusions(list(&[format!("devin:{HIDDEN}")], &[&target]));
    index_all(&mixed_devin);
    Connection::open(&ctx.roots.devin_sessions_db)
        .unwrap()
        .execute("DELETE FROM sessions WHERE id='devin-drop'", [])
        .unwrap();
    assert_eq!(
        session_ids(&mixed_devin, Agent::Devin).data.unwrap(),
        Vec::<String>::new()
    );
    assert_eq!(holding(&ctx.index_dir, RARE), Vec::<PathBuf>::new());
}
