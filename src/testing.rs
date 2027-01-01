use crate::{
    Agent, Context, Diagnostic, Discovery, Entry, Exclusions, ParsedSession, RawSession,
    RefreshOptions, SessionKey,
    index::{DATABASE, IndexSession},
    resolve_roots,
    sources::{Source, source_for},
};
use rusqlite::Connection;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
};

pub(crate) struct ContextBuilder {
    base: PathBuf,
    index_dir: PathBuf,
}

pub(crate) fn context_at(base: &Path) -> ContextBuilder {
    ContextBuilder {
        base: base.into(),
        index_dir: base.join("index"),
    }
}

pub(crate) fn context(base: &Path) -> Context {
    context_at(base).build()
}

pub(crate) fn devin_store(ctx: &Context) -> Connection {
    let path = &ctx.roots.devin_sessions_db;
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let store = Connection::open(path).unwrap();
    store
        .execute_batch(include_str!("../tests/fixtures/devin-schema.sql"))
        .unwrap();
    store
}

pub(crate) fn antigravity_store(dir: &Path) -> (Context, PathBuf) {
    let top = SessionKey {
        agent: Agent::Antigravity,
        id: "top".into(),
    };
    let ctx = context(dir).with_exclusions(Exclusions::new(BTreeSet::from([top]), []).unwrap());
    let root = &ctx.roots.antigravity_data;
    fs::create_dir_all(root.join("conversations")).unwrap();
    let summaries = root.join("conversation_summaries.db");
    Connection::open(&summaries)
        .unwrap()
        .execute_batch(
            "CREATE TABLE conversation_summaries(conversation_id TEXT PRIMARY KEY, title TEXT, step_count INTEGER, workspace_uris TEXT, last_modified_time TEXT, parent_conversation_id TEXT);
             INSERT INTO conversation_summaries VALUES('child','Child',1,'','2026-08-10 10:00:00+00:00',NULL);",
        )
        .unwrap();
    Connection::open(root.join("conversations/child.db"))
        .unwrap()
        .execute_batch(
            "CREATE TABLE steps(idx INTEGER PRIMARY KEY, step_type INTEGER, status INTEGER, metadata BLOB, error_details BLOB, step_payload BLOB, step_format INTEGER);
             INSERT INTO steps VALUES(0,14,3,NULL,NULL,X'080e20032a080a0608a0c2e6d3069a010f120d6e61746976652070726f6d7074',0);",
        )
        .unwrap();
    (ctx, summaries)
}

impl ContextBuilder {
    pub(crate) fn index_dir(self, index_dir: PathBuf) -> Self {
        Self { index_dir, ..self }
    }

    pub(crate) fn build(self) -> Context {
        Context::new(
            resolve_roots(&self.base, &BTreeMap::new()).unwrap(),
            self.index_dir,
            self.base,
            0,
            "UTC".into(),
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Fault {
    Fails,
    AsksForRecheck,
    ExcludedThenFails,
    FailsThenExcluded,
}

/// A reader that cannot read any session now.
pub(crate) struct FaultySource {
    reader: Box<dyn Source>,
    fault: Fault,
    meanwhile: Box<dyn Fn() + Send + Sync>,
    reads: AtomicUsize,
}

impl FaultySource {
    pub(crate) fn new(
        ctx: &Context,
        fault: Fault,
        meanwhile: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        Self {
            reader: source_for(&ctx.discovery(), Agent::Antigravity).unwrap(),
            fault,
            meanwhile: Box::new(meanwhile),
            reads: AtomicUsize::new(0),
        }
    }
}

impl Source for FaultySource {
    fn agent(&self) -> Agent {
        self.reader.agent()
    }
    fn discover_with(
        &self,
        ctx: &slugline::DiscoveryContext,
        previous: Option<&dyn slugline::sources::DiscoveryLookup>,
    ) -> slugline::Result<Discovery> {
        self.reader.discover_with(ctx, previous)
    }
    fn inventory(
        &self,
        ctx: &slugline::DiscoveryContext,
        lookup: Option<&dyn slugline::sources::DiscoveryLookup>,
        key: Option<&SessionKey>,
    ) -> slugline::Result<slugline::Inventory> {
        self.reader.inventory(ctx, lookup, key)
    }
    fn parse(
        &self,
        raw: &RawSession,
        options: &slugline::sources::ParseOptions,
        observer: Option<&mut dyn slugline::sources::ParseObserver>,
        _: &mut dyn FnMut(Entry) -> slugline::Result<()>,
    ) -> slugline::Result<ParsedSession> {
        let parsed = self.reader.parse(raw, options, observer, &mut |_| Ok(()));
        (self.meanwhile)();
        let first = self.reads.fetch_add(1, Ordering::Relaxed) == 0;
        let excluded = || Err(slugline::Error::Excluded(Exclusions::default()));
        match (self.fault, first) {
            (Fault::AsksForRecheck, _) => parsed.map(|parsed| ParsedSession {
                complete: false,
                recheck: true,
                ..parsed
            }),
            (Fault::ExcludedThenFails, true) | (Fault::FailsThenExcluded, false) => excluded(),
            _ => Err(slugline::Error::InvalidArgument("unreadable".into())),
        }
    }
    fn transcript<'a>(&self, raw: &'a RawSession) -> Option<&'a Path> {
        self.reader.transcript(raw)
    }
    fn drifted(&self, raw: &RawSession) -> bool {
        self.reader.drifted(raw)
    }
}

const EARLIER_REASON: &str = "a reason of the older reader";

/// Whether the reason of the stored result is given and also that a new read failed.
pub(crate) fn tells_of_kept_result(diagnostics: &[Diagnostic]) -> bool {
    diagnostics.iter().any(|d| d.message == EARLIER_REASON)
        && diagnostics
            .iter()
            .any(|d| d.code == "source_unavailable" && d.message.contains("earlier result is used"))
}

/// Indexes the conversation of an Antigravity store and turns its row into what an older reader
/// leaves behind after a partial read.
pub(crate) fn index_with_older_reader(ctx: &Context) -> IndexSession {
    let mut index = IndexSession::open(ctx).unwrap();
    index
        .refresh(
            &BTreeSet::from([Agent::Antigravity]),
            &RefreshOptions::QUERY,
        )
        .unwrap();
    drop(index);
    let diagnostics = serde_json::json!([{
        "agent": "antigravity", "source": null,
        "code": "unsupported_transcript", "message": EARLIER_REASON,
    }]);
    let changed = Connection::open(ctx.index_dir.join(DATABASE))
        .unwrap()
        .execute(
            "UPDATE sources SET status='partial',state=NULL,diagnostics=?1",
            [diagnostics.to_string()],
        )
        .unwrap();
    assert_eq!(changed, 1);
    IndexSession::open(ctx).unwrap()
}

type Meanwhile = fn(&Context);

fn nothing(_: &Context) {}

fn summaries(ctx: &Context) -> Connection {
    Connection::open(ctx.roots.antigravity_data.join("conversation_summaries.db")).unwrap()
}

fn rename(ctx: &Context) {
    summaries(ctx)
        .execute("UPDATE conversation_summaries SET title='Renamed'", [])
        .unwrap();
}

fn delete(ctx: &Context) {
    summaries(ctx)
        .execute("DELETE FROM conversation_summaries", [])
        .unwrap();
    let _ = fs::remove_file(ctx.roots.antigravity_data.join("conversations/child.db"));
}

/// Moves the conversation to the listed folder and damages the title database, so that the next
/// inventory is incomplete.
fn hide(ctx: &Context) {
    let root = &ctx.roots.antigravity_data;
    let _ = fs::rename(
        root.join("conversations/child.db"),
        ctx.cwd.join(QUARANTINE).join("child.db"),
    );
    fs::write(root.join("conversation_summaries.db"), "damaged").unwrap();
}

const QUARANTINE: &str = "quarantine";

#[derive(Clone, Copy)]
pub(crate) enum Listed {
    Nothing,
    Conversation,
    Folder,
}

/// A read that goes wrong, of a session with an outdated row.
pub(crate) struct FaultyRead {
    pub(crate) name: &'static str,
    fault: Fault,
    listed: Listed,
    meanwhile: Meanwhile,
    /// Whether the stored result stays.
    pub(crate) kept: bool,
}

impl FaultyRead {
    pub(crate) fn prepare(&self, dir: &Path) -> (IndexSession, FaultySource) {
        let (ctx, _) = antigravity_store(dir);
        let folder = ctx.cwd.join(QUARANTINE);
        fs::create_dir_all(&folder).unwrap();
        let ctx = match self.listed {
            Listed::Nothing => ctx.with_exclusions(Exclusions::default()),
            Listed::Conversation => ctx,
            Listed::Folder => {
                ctx.with_exclusions(Exclusions::new(BTreeSet::new(), [folder]).unwrap())
            }
        };
        let index = index_with_older_reader(&ctx);
        let meanwhile = self.meanwhile;
        let store = ctx.clone();
        let source = FaultySource::new(&ctx, self.fault, move || meanwhile(&store));
        (index, source)
    }
}

const fn faulty(
    name: &'static str,
    fault: Fault,
    listed: Listed,
    meanwhile: Meanwhile,
    kept: bool,
) -> FaultyRead {
    FaultyRead {
        name,
        fault,
        listed,
        meanwhile,
        kept,
    }
}

#[rustfmt::skip]
pub(crate) const FAULTY_READS: [FaultyRead; 13] = [
    faulty("fails", Fault::Fails, Listed::Nothing, nothing, true),
    faulty("recheck", Fault::AsksForRecheck, Listed::Nothing, nothing, true),
    faulty("changes", Fault::Fails, Listed::Nothing, rename, true),
    faulty("fails, conversation listed", Fault::Fails, Listed::Conversation, nothing, true),
    faulty("recheck, conversation listed", Fault::AsksForRecheck, Listed::Conversation, nothing, true),
    faulty("fails, folder listed", Fault::Fails, Listed::Folder, nothing, true),
    faulty("recheck, folder listed", Fault::AsksForRecheck, Listed::Folder, nothing, true),
    faulty("changes, conversation listed", Fault::Fails, Listed::Conversation, rename, false),
    faulty("changes, folder listed", Fault::Fails, Listed::Folder, rename, false),
    faulty("gone, conversation listed", Fault::Fails, Listed::Conversation, delete, false),
    faulty("moves to the listed folder", Fault::Fails, Listed::Folder, hide, false),
    faulty("excluded, then fails", Fault::ExcludedThenFails, Listed::Conversation, nothing, false),
    faulty("fails, then excluded", Fault::FailsThenExcluded, Listed::Conversation, nothing, false),
];
