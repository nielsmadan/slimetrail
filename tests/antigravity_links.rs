#[allow(dead_code)]
mod support;
use rusqlite::{Connection, OptionalExtension};
use slimetrail::{index::DATABASE, *};
use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    sync::Once,
    time::{Duration, SystemTime},
};
use support::{RefreshSpy, forge_record, holding};

const WAIT: Duration = Duration::from_secs(5);
// The last character occurs nowhere else, so its bytes reveal text and full-text postings alike.
const MARKER: &str = "leakedword \u{2E0E}";
const RARE: &[u8] = "\u{2E0E}".as_bytes();
const NOT_CLEARED: ForgetCheck = ForgetCheck::not_checked(ForgetCheckReason::NotCleared);

/// `leaf-0001` names `middle-0002`, which names `top-0003`.
struct Store {
    _dir: tempfile::TempDir,
    ctx: Context,
}

fn parent(id: &str) -> Vec<u8> {
    support::proto_bytes(6, id)
}

fn root(id: &str) -> Vec<u8> {
    support::proto_bytes(5, id)
}

#[derive(Default)]
struct Conversation<'a> {
    id: &'a str,
    text: &'a str,
    /// The parent in the shared summaries.
    indexed: Option<&'a str>,
    native: Option<Vec<u8>>,
}

fn conversation(id: &str) -> Conversation<'_> {
    Conversation {
        id,
        text: "words",
        ..Conversation::default()
    }
}

fn add(ctx: &Context, new: &Conversation<'_>) {
    let path = ctx.roots.antigravity_data.join("conversation_summaries.db");
    let summaries = if path.exists() {
        Connection::open(path).unwrap()
    } else {
        support::antigravity_summary(ctx)
    };
    let database = support::antigravity_native(
        ctx,
        &summaries,
        new.id,
        new.text,
        new.indexed,
        new.native.as_deref(),
    );
    // Slugline withholds the links of a database that was just written.
    set_mtime(&database, SystemTime::now() - Duration::from_secs(60));
}

fn set_mtime(database: &Path, time: SystemTime) {
    let file = fs::File::options().write(true).open(database).unwrap();
    file.set_modified(time).unwrap();
}

fn database(ctx: &Context, id: &str) -> PathBuf {
    let conversations = ctx.roots.antigravity_data.join("conversations");
    conversations.join(format!("{id}.db"))
}

fn remove(ctx: &Context, id: &str) {
    let summaries = ctx.roots.antigravity_data.join("conversation_summaries.db");
    Connection::open(summaries)
        .unwrap()
        .execute(
            "DELETE FROM conversation_summaries WHERE conversation_id=?1",
            [id],
        )
        .unwrap();
    fs::remove_file(database(ctx, id)).unwrap();
}

fn entitle(ctx: &Context, id: &str, title: Option<&str>) {
    let summaries = ctx.roots.antigravity_data.join("conversation_summaries.db");
    Connection::open(summaries)
        .unwrap()
        .execute(
            "UPDATE conversation_summaries SET title=?1 WHERE conversation_id=?2",
            (title, id),
        )
        .unwrap();
}

/// The schema stays readable, the rows do not.
fn damage_steps(ctx: &Context, id: &str) {
    let path = database(ctx, id);
    let (page, size): (u64, u64) = Connection::open(&path)
        .unwrap()
        .query_row(
            "SELECT rootpage,page_size FROM sqlite_schema,pragma_page_size WHERE name='steps'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    let mut bytes = fs::read(&path).unwrap();
    let start = usize::try_from((page - 1) * size).unwrap();
    bytes[start..start + usize::try_from(size).unwrap()].fill(0xff);
    fs::write(&path, bytes).unwrap();
    set_mtime(&path, SystemTime::now() - Duration::from_secs(60));
}

fn break_database(ctx: &Context, id: &str) {
    fs::write(database(ctx, id), "not a database").unwrap();
}

fn listing(ctx: &Context, ids: &[&str], paths: &[&Path]) -> Context {
    let keys = ids.iter().map(|id| SessionKey {
        agent: Agent::Antigravity,
        id: (*id).into(),
    });
    let paths = paths.iter().map(|path| (*path).to_owned());
    let list = Exclusions::new(keys.collect(), paths).unwrap();
    ctx.clone().with_exclusions(list)
}

fn with(new: &[Conversation<'_>]) -> Store {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    for new in new {
        add(&ctx, new);
    }
    Store { _dir: dir, ctx }
}

fn family() -> Store {
    with(&[
        conversation("open-0009"),
        Conversation {
            native: Some(parent("middle-0002")),
            ..conversation("leaf-0001")
        },
        conversation("top-0003"),
        Conversation {
            native: Some(parent("top-0003")),
            ..conversation("middle-0002")
        },
    ])
}

/// `leaf-0001` holds the marker and names `top-0003` only as its root.
fn rooted() -> Store {
    with(&[
        conversation("open-0009"),
        conversation("top-0003"),
        Conversation {
            text: MARKER,
            native: Some(root("top-0003")),
            ..conversation("leaf-0001")
        },
    ])
}

impl Store {
    fn listing(&self, ids: &[&str]) -> Context {
        listing(&self.ctx, ids, &[])
    }

    fn index(&self) -> Connection {
        Connection::open(self.ctx.index_dir.join(DATABASE)).unwrap()
    }

    /// Changes the index as another process would, and leaves no log behind.
    fn edit(&self, sql: &str) {
        let batch = format!(
            "PRAGMA foreign_keys=ON; PRAGMA secure_delete=ON; {sql};
             PRAGMA wal_checkpoint(TRUNCATE);"
        );
        self.index().execute_batch(&batch).unwrap();
    }

    fn ids(&self, table: &str) -> Vec<String> {
        self.index()
            .prepare(&format!("SELECT id FROM {table} ORDER BY id"))
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    fn rows(&self) -> Vec<String> {
        self.ids("conversation_links")
    }

    fn holds(&self, needle: &[u8]) -> bool {
        !holding(&self.ctx.index_dir, needle).is_empty()
    }

    /// Files other than the record of the list itself.
    fn mentioning(&self, id: &str) -> Vec<PathBuf> {
        holding(&self.ctx.index_dir, id.as_bytes())
            .into_iter()
            .filter(|path| path.file_name().unwrap() != "exclusions.json")
            .collect()
    }

    /// Deletes source rows, but keeps the links that go with them.
    fn delete_sources(&self, ids: &str) {
        self.edit(&format!(
            "CREATE TEMP TABLE kept AS SELECT * FROM conversation_links;
             DELETE FROM sources WHERE id IN ({ids});
             INSERT OR IGNORE INTO conversation_links SELECT * FROM kept"
        ));
    }

    /// Gives the conversation a database that names `root`, and more text.
    fn rewrite(&self, id: &str, named: &str, text: &str) {
        remove(&self.ctx, id);
        let native = Some(root(named));
        add(
            &self.ctx,
            &Conversation {
                text,
                native,
                ..conversation(id)
            },
        );
    }

    fn forget_table(&self) {
        self.edit("DROP TRIGGER conversation_links_source; DROP TABLE conversation_links");
    }
}

fn refreshed(ctx: &Context) -> Envelope<IndexStats> {
    let agents = BTreeSet::from([Agent::Antigravity]);
    refresh(ctx, &agents, &RefreshOptions::FULL).unwrap()
}

fn index_all(ctx: &Context) {
    let done = refreshed(ctx);
    assert!(!done.incomplete, "{:?}", done.diagnostics);
}

struct Searched {
    ids: BTreeSet<String>,
    clearings: usize,
    asks_for_refresh: bool,
}

fn searched(ctx: &Context) -> Searched {
    let spy = RefreshSpy::default();
    let filter = Filter {
        agents: BTreeSet::from([Agent::Antigravity]),
        scope: Scope::All,
        cwd: "/fixture/project".into(),
        ..Filter::default()
    };
    let options = RefreshOptions {
        observer: Some(&spy),
        ..RefreshOptions::QUERY
    };
    let found = search(ctx, &support::search_options("words", filter), &options).unwrap();
    let results = found.data.unwrap().results;
    Searched {
        ids: results.into_iter().map(|hit| hit.session.key.id).collect(),
        clearings: spy.clearings(),
        asks_for_refresh: !spy.asked().is_empty(),
    }
}

fn ids(expected: &[&str]) -> BTreeSet<String> {
    expected.iter().map(|id| (*id).to_owned()).collect()
}

fn forgotten(ctx: &Context) -> ForgetStats {
    let options = ForgetOptions {
        wait: WAIT,
        observer: None,
    };
    forget(ctx, &options).unwrap().data.unwrap()
}

fn checked(ctx: &Context) -> ForgetCheck {
    forget_check(ctx, WAIT).unwrap().data.unwrap()
}

#[test]
fn a_search_that_reads_new_links_asks_for_a_refresh_once() {
    let store = family();
    index_all(&store.ctx);
    let listing = store.listing(&["elsewhere-0008"]);

    assert!(searched(&listing).asks_for_refresh);
    index_all(&listing);

    assert_eq!(
        store.rows(),
        ["leaf-0001", "middle-0002", "open-0009", "top-0003"]
    );
    assert!(!searched(&listing).asks_for_refresh);
}

#[test]
fn links_of_hidden_conversations_do_not_ask_for_a_refresh() {
    let store = family();
    let listing = store.listing(&["top-0003"]);
    index_all(&listing);

    assert_eq!(store.rows(), ["open-0009"]);
    let found = searched(&listing);
    assert_eq!(found.ids, ids(&["open-0009"]));
    assert!(!found.asks_for_refresh);
}

#[test]
fn a_conversation_that_was_just_written_does_not_ask_for_a_refresh() {
    let store = family();
    let later = SystemTime::now() + Duration::from_secs(3600);
    set_mtime(&database(&store.ctx, "open-0009"), later);
    let listing = store.listing(&["elsewhere-0008"]);
    index_all(&listing);

    assert_eq!(store.rows(), ["leaf-0001", "middle-0002", "top-0003"]);
    assert!(!searched(&listing).asks_for_refresh);
}

#[test]
fn a_read_uses_stored_links() {
    let store = family();
    let listing = store.listing(&["elsewhere-0008"]);
    index_all(&listing);
    let read = || {
        let key = "antigravity:leaf-0001".parse().unwrap();
        let options = RefreshOptions::QUERY;
        entries(&listing, &key, &options, &mut |_| Ok(())).unwrap()
    };
    assert!(!read().incomplete);

    // Only the stored links say that the two conversations are each other's parent.
    store.edit(
        "UPDATE conversation_links SET links=json_set(links,'$.parent',
           json('{\"agent\":\"antigravity\",\"id\":\"leaf-0001\"}')) WHERE id='middle-0002'",
    );

    assert!(read().incomplete);
}

#[test]
fn listing_a_conversation_removes_the_links_of_its_family_from_the_index_file() {
    for (listed, removed, kept) in [
        ("top-0003", 3, vec!["open-0009"]),
        ("middle-0002", 2, vec!["open-0009", "top-0003"]),
    ] {
        let store = family();
        index_all(&store.listing(&["elsewhere-0008"]));
        let listing = store.listing(&["elsewhere-0008", listed]);
        assert_eq!(checked(&listing), ForgetCheck::holds(removed), "{listed}");

        assert_eq!(searched(&listing).ids, ids(&kept), "{listed}");

        assert_eq!(store.rows(), kept, "{listed}");
        assert_eq!(checked(&listing), ForgetCheck::clear(), "{listed}");
        for gone in ["leaf-0001", "middle-0002", "top-0003"] {
            if !kept.contains(&gone) {
                assert_eq!(store.mentioning(gone), [] as [PathBuf; 0], "{listed}");
            }
        }
    }
}

#[test]
fn listing_a_root_clears_the_text_of_a_session_that_only_its_links_tie_to_it() {
    let store = rooted();
    index_all(&store.listing(&["elsewhere-0008"]));
    assert!(store.holds(RARE));
    let listing = store.listing(&["top-0003"]);
    assert_eq!(checked(&listing), ForgetCheck::holds(2));

    let done = forgotten(&listing);

    assert_eq!((done.removed, done.unmatched), (2, Vec::new()));
    assert!(!store.holds(RARE));
    assert_eq!(checked(&listing), ForgetCheck::clear());
}

#[test]
fn links_lead_past_a_conversation_without_a_session() {
    let store = with(&[
        conversation("open-0009"),
        conversation("top-0003"),
        Conversation {
            native: Some(parent("top-0003")),
            ..conversation("middle-0002")
        },
        Conversation {
            text: MARKER,
            native: Some(parent("middle-0002")),
            ..conversation("leaf-0001")
        },
    ]);
    index_all(&store.listing(&["elsewhere-0008"]));
    store.edit("DELETE FROM sessions WHERE id='middle-0002'");
    let listing = store.listing(&["top-0003"]);

    assert_eq!(forgotten(&listing).removed, 3);

    assert!(!store.holds(RARE));
    assert_eq!(store.ids("sessions"), ["open-0009"]);
}

#[test]
fn clearing_keeps_the_sessions_that_slugline_shows() {
    let summary_overrides = [
        conversation("top-0003"),
        conversation("other-0004"),
        Conversation {
            indexed: Some("other-0004"),
            native: Some(parent("top-0003")),
            ..conversation("leaf-0001")
        },
    ];
    let root_is_a_descendant = [
        conversation("top-0003"),
        Conversation {
            native: Some(parent("top-0003")),
            ..conversation("middle-0002")
        },
        Conversation {
            native: Some(root("middle-0002")),
            ..conversation("leaf-0001")
        },
    ];
    for (name, conversations) in [
        ("summary overrides", summary_overrides),
        ("root is a descendant", root_is_a_descendant),
    ] {
        let store = with(&conversations);
        index_all(&store.listing(&["elsewhere-0008"]));
        let listing = store.listing(&["top-0003"]);

        forgotten(&listing);

        let kept = store.ids("sessions");
        assert!(kept.contains(&"leaf-0001".to_owned()), "{name}");
        assert!(!store.rows().contains(&"leaf-0001".to_owned()), "{name}");
        index_all(&listing);
        assert_eq!(store.ids("sessions"), kept, "{name}");
    }
}

#[test]
fn a_path_hides_no_conversation_beyond_the_children_of_its_own() {
    for (name, links, kept) in [
        ("root", root("top-0003"), true),
        ("parent", parent("top-0003"), false),
        ("grandparent", parent("middle-0002"), true),
    ] {
        let store = with(&[
            conversation("top-0003"),
            Conversation {
                native: Some(parent("top-0003")),
                ..conversation("middle-0002")
            },
            Conversation {
                native: Some(links),
                ..conversation("leaf-0001")
            },
        ]);
        index_all(&store.listing(&["elsewhere-0008"]));
        let listing = listing(
            &store.ctx,
            &["elsewhere-0008"],
            &[&database(&store.ctx, "top-0003")],
        );

        forgotten(&listing);

        assert_eq!(
            store.ids("sessions").contains(&"leaf-0001".to_owned()),
            kept,
            "{name}"
        );
        assert_eq!(checked(&listing), ForgetCheck::clear(), "{name}");
        // Slugline shows both without the parent that is hidden.
        index_all(&listing);
        assert_eq!(
            store.ids("sessions"),
            ["leaf-0001", "middle-0002"],
            "{name}"
        );
        assert_eq!(checked(&listing), ForgetCheck::clear(), "{name}");
    }
}

#[test]
fn an_index_of_a_build_without_the_table_can_be_cleared() {
    type Clear = fn(&Context);
    let ways: [(&str, Clear); 2] = [
        ("forget", |ctx| {
            assert_eq!(forgotten(ctx).removed, 1);
        }),
        ("a grown list", |ctx| index_all(ctx)),
    ];
    for (name, clear) in ways {
        let store = with(&[
            conversation("open-0009"),
            Conversation {
                text: MARKER,
                ..conversation("top-0003")
            },
        ]);
        index_all(&store.listing(&["elsewhere-0008"]));
        store.forget_table();
        let listing = store.listing(&["elsewhere-0008", "top-0003"]);

        clear(&listing);

        assert!(!store.holds(RARE), "{name}");
        index_all(&listing);
        assert_eq!(store.rows(), ["open-0009"], "{name}");
        assert_eq!(checked(&listing), ForgetCheck::clear(), "{name}");
    }
}

#[test]
fn an_index_file_of_a_build_without_the_table_gains_it() {
    let store = family();
    let listing = store.listing(&["elsewhere-0008"]);
    index_all(&listing);
    store.forget_table();

    let found = searched(&listing);
    assert_eq!(
        found.ids,
        ids(&["leaf-0001", "middle-0002", "open-0009", "top-0003"])
    );
    assert!(found.asks_for_refresh);
    index_all(&listing);

    assert_eq!(store.rows().len(), 4);
}

#[test]
fn what_a_build_without_the_table_leaves_behind_is_cleared() {
    let store = rooted();
    index_all(&store.listing(&["elsewhere-0008"]));
    let listing = store.listing(&["elsewhere-0008", "top-0003"]);
    store.edit(
        "DELETE FROM sources WHERE id='top-0003';
         INSERT INTO search_fts(search_fts) VALUES('optimize'); PRAGMA incremental_vacuum",
    );
    forge_record(&listing);
    assert_eq!(store.rows(), ["leaf-0001", "open-0009"]);
    assert_eq!(checked(&listing), ForgetCheck::holds(1));

    assert_eq!(searched(&listing).ids, ids(&["open-0009"]));

    assert_eq!(store.rows(), ["open-0009"]);
    assert!(!store.holds(RARE));
    assert_eq!(store.mentioning("top-0003"), [] as [PathBuf; 0]);
    assert_eq!(checked(&listing), ForgetCheck::clear());
}

#[test]
fn a_conversation_of_which_only_links_are_stored_counts_once() {
    let store = family();
    index_all(&store.listing(&["elsewhere-0008"]));
    store.edit(
        "CREATE TEMP TABLE kept AS SELECT * FROM conversation_links;
         DELETE FROM sources WHERE id IN ('top-0003','middle-0002');
         INSERT OR IGNORE INTO conversation_links SELECT * FROM kept",
    );
    let listing = store.listing(&["top-0003"]);
    assert_eq!(checked(&listing), ForgetCheck::holds(3));

    let done = forgotten(&listing);

    assert_eq!((done.removed, done.unmatched), (3, Vec::new()));
}

#[test]
fn links_of_a_database_that_is_gone_leave_the_index_file() {
    let store = family();
    let listing = listing(
        &store.ctx,
        &["elsewhere-0008"],
        &[Path::new("/fixture/held")],
    );
    add(&store.ctx, &conversation("alone-0006"));
    index_all(&listing);
    // Without its source row, only the check of the database itself can find the link.
    store.delete_sources("'alone-0006'");
    assert_eq!(checked(&listing), ForgetCheck::clear());
    remove(&store.ctx, "alone-0006");

    index_all(&store.ctx);

    assert!(!store.rows().contains(&"alone-0006".to_owned()));
    assert_eq!(store.mentioning("alone-0006"), [] as [PathBuf; 0]);
    // The database can have moved to the listed path.
    assert_eq!(checked(&listing), NOT_CLEARED);
}

#[test]
fn links_that_lead_to_a_listed_conversation_stay_while_the_store_cannot_be_read() {
    let store = family();
    let before = store.listing(&["elsewhere-0008"]);
    index_all(&before);
    store.delete_sources("'middle-0002'");
    remove(&store.ctx, "middle-0002");
    let summaries = store
        .ctx
        .roots
        .antigravity_data
        .join("conversation_summaries.db");
    fs::write(&summaries, "not a database").unwrap();

    assert!(refreshed(&before).incomplete);

    assert!(store.rows().contains(&"middle-0002".to_owned()));
}

#[test]
fn links_stay_while_their_conversation_is_indexed_from_other_files() {
    let store = with(&[conversation("open-0009")]);
    let data = &store.ctx.roots.antigravity_data;
    let summaries = Connection::open(data.join("conversation_summaries.db")).unwrap();
    support::antigravity_legacy(&store.ctx, &summaries, "export-0005", "words");
    drop(summaries);
    let listing = store.listing(&["elsewhere-0008"]);
    refreshed(&listing);
    store.edit(&format!(
        "INSERT INTO conversation_links
         SELECT namespace,replace(database,'open-0009','export-0005'),'export-0005',
           replace(links,'open-0009','export-0005') FROM conversation_links;
         INSERT INTO conversation_links
         SELECT namespace,'{}/conversations/alone-0006.db','alone-0006',
           replace(links,'open-0009','alone-0006') FROM conversation_links WHERE id='open-0009'",
        data.display()
    ));

    refreshed(&listing);

    assert_eq!(store.rows(), ["export-0005", "open-0009"]);
}

#[test]
fn links_of_a_changed_database_are_replaced() {
    let store = family();
    let listing = store.listing(&["elsewhere-0008"]);
    index_all(&listing);
    let earlier = SystemTime::now() - Duration::from_secs(3600);
    set_mtime(&database(&store.ctx, "open-0009"), earlier);
    assert!(searched(&listing).asks_for_refresh);

    index_all(&listing);

    assert!(!searched(&listing).asks_for_refresh);
}

#[test]
fn an_entry_that_matches_only_stored_links_is_not_reported_as_unmatched() {
    let store = rooted();
    index_all(&store.listing(&["elsewhere-0008"]));
    store.delete_sources("'leaf-0001','top-0003'");
    store.edit("DELETE FROM conversation_links WHERE id='top-0003'");

    let done = forgotten(&store.listing(&["top-0003"]));

    assert_eq!((done.removed, done.unmatched), (1, Vec::new()));
}

#[test]
fn links_that_cannot_be_used_are_replaced() {
    let store = family();
    let listing = store.listing(&["elsewhere-0008"]);
    index_all(&listing);
    let stored = || {
        store
            .index()
            .query_row(
                "SELECT links FROM conversation_links WHERE id='leaf-0001'",
                [],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .unwrap()
    };
    let before = stored();
    store.edit("UPDATE conversation_links SET links='{' WHERE id='leaf-0001'");
    assert_eq!(checked(&listing), ForgetCheck::holds(1));

    assert!(searched(&listing).asks_for_refresh);
    assert_eq!(checked(&listing), ForgetCheck::clear());
    index_all(&listing);

    assert_eq!(stored(), before);
}

#[test]
fn a_writer_takes_newly_named_conversations_out_of_the_record() {
    let store = family();
    let ghost = database(&store.ctx, "ghost-0005");
    add(
        &store.ctx,
        &Conversation {
            native: Some(root("ghost-0005")),
            ..conversation("rooted-0004")
        },
    );
    for (name, list) in [
        ("ID", store.listing(&["ghost-0005", "elsewhere-0008"])),
        (
            "path",
            listing(&store.ctx, &["elsewhere-0008"], &[ghost.as_path()]),
        ),
    ] {
        index_all(&list);
        let recorded = || {
            fs::read_to_string(store.ctx.index_dir.join("exclusions.json"))
                .unwrap_or_default()
                .contains("ghost-0005")
        };
        assert!(recorded(), "{name}");
        assert!(!store.rows().contains(&"rooted-0004".to_owned()), "{name}");

        index_all(&store.listing(&["elsewhere-0008"]));

        assert!(store.rows().contains(&"rooted-0004".to_owned()), "{name}");
        assert!(!recorded(), "{name}");
    }
}

#[test]
fn a_run_without_a_list_takes_the_parent_it_reads_out_of_the_record() {
    let store = with(&[Conversation {
        indexed: Some("ghost-0005"),
        ..conversation("leaf-0001")
    }]);
    let listing = store.listing(&["ghost-0005"]);
    index_all(&listing);
    let record = store.ctx.index_dir.join("exclusions.json");
    assert!(fs::read_to_string(&record).unwrap().contains("ghost-0005"));

    index_all(&store.ctx);

    let left = fs::read_to_string(&record).unwrap_or_default();
    assert!(!left.contains("ghost-0005"));
}

#[test]
fn a_parent_in_one_store_folder_keeps_a_copy_in_another_in_the_record() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    let [first, second] = ["first", "second"].map(|name| at(&ctx, &dir.path().join(name)));
    add(&first, &conversation("open-0009"));
    let child = Conversation {
        native: Some(parent("twin-0001")),
        ..conversation("child-0002")
    };
    add(&second, &child);
    let stores = Stores {
        antigravity: vec![second.roots.antigravity_data],
        ..Stores::default()
    };
    let both = first.clone().with_stores(stores);
    let listing = listing(&both, &[], &[&database(&first, "twin-0001")]);
    index_all(&listing);

    // A shorter list reads every conversation again.
    assert_eq!(refreshed(&both).data.unwrap().reparsed, 2);

    assert_eq!(checked(&listing), ForgetCheck::clear());
}

#[test]
fn a_conversation_whose_source_changes_gets_its_links_again() {
    let store = family();
    let listing = store.listing(&["elsewhere-0008"]);
    index_all(&listing);
    let sources = || {
        store
            .index()
            .query_row(
                "SELECT group_concat(source) FROM sources WHERE id='leaf-0001'",
                [],
                |row| row.get::<_, String>(0),
            )
            .unwrap()
    };
    let before = sources();
    store.edit(
        "PRAGMA foreign_keys=OFF;
         UPDATE sources SET source='/fixture/earlier.pb' WHERE id='leaf-0001';
         UPDATE sessions SET source='/fixture/earlier.pb' WHERE id='leaf-0001';
         UPDATE entries SET source='/fixture/earlier.pb' WHERE id='leaf-0001';
         UPDATE search_documents SET source='/fixture/earlier.pb' WHERE id='leaf-0001'",
    );

    index_all(&listing);
    assert_eq!(sources(), before);
    index_all(&listing);

    assert_eq!(store.rows().len(), 4);
}

/// How often a run begins to clear the index.
fn clearings_of(ctx: &Context) -> usize {
    let spy = RefreshSpy::default();
    let options = RefreshOptions {
        observer: Some(&spy),
        ..RefreshOptions::FULL
    };
    refresh(ctx, &BTreeSet::from([Agent::Antigravity]), &options).unwrap();
    spy.clearings()
}

/// Lets each caller index and search several times, and expects no clearing after its first run.
fn assert_settles(callers: &[Context]) {
    let mut asked = Vec::new();
    for round in 0..4 {
        for (caller, ctx) in callers.iter().enumerate() {
            let clearings = clearings_of(ctx);
            let found = searched(ctx);
            asked.push((
                round,
                caller,
                clearings + found.clearings,
                found.asks_for_refresh,
            ));
        }
    }
    let settled = |&(round, _, clearings, asks): &(i32, usize, usize, bool)| {
        round == 0 || (clearings == 0 && !asks)
    };
    assert!(asked.iter().all(settled), "{asked:?}");
}

fn at(ctx: &Context, folder: &Path) -> Context {
    let mut other = ctx.clone();
    other.roots.antigravity_data = folder.to_owned();
    other
}

/// Two folders that both hold `twin-0001`. In the second, `child-0002` names it as its parent.
fn twins(dir: &Path) -> [Context; 2] {
    let ctx = support::context(dir);
    let [first, second] = ["first", "second"].map(|name| at(&ctx, &dir.join(name)));
    for ctx in [&first, &second] {
        add(ctx, &conversation("twin-0001"));
    }
    add(
        &second,
        &Conversation {
            native: Some(parent("twin-0001")),
            ..conversation("child-0002")
        },
    );
    [first, second]
}

#[test]
fn a_listed_copy_in_one_store_folder_does_not_clear_the_other_again_and_again() {
    for whole_folder in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let [first, second] = twins(dir.path());
        let stores = Stores {
            antigravity: vec![second.roots.antigravity_data],
            ..Stores::default()
        };
        let listed = if whole_folder {
            first.roots.antigravity_data.clone()
        } else {
            database(&first, "twin-0001")
        };
        let ctx = listing(&first.with_stores(stores), &[], &[&listed]);

        assert_settles(std::slice::from_ref(&ctx));

        let found = searched(&ctx).ids;
        assert!(found.contains("child-0002"), "{whole_folder} {found:?}");
    }
}

#[test]
fn a_listed_copy_under_one_set_of_roots_does_not_clear_the_other_again_and_again() {
    let dir = tempfile::tempdir().unwrap();
    let callers = twins(dir.path());
    let listed = database(&callers[0], "twin-0001");
    let callers = callers.map(|ctx| listing(&ctx, &[], &[&listed]));

    assert_settles(&callers);

    assert_eq!(searched(&callers[0]).ids, ids(&[]));
    assert_eq!(searched(&callers[1]).ids, ids(&["child-0002", "twin-0001"]));
}

#[test]
fn deleting_a_conversation_keeps_the_links_of_another_set_of_roots() {
    let dir = tempfile::tempdir().unwrap();
    let callers = twins(dir.path());
    let [first, second] = callers
        .each_ref()
        .map(|ctx| listing(ctx, &["else-0008"], &[]));
    index_all(&first);
    index_all(&second);
    remove(&first, "twin-0001");

    index_all(&first);

    assert!(!searched(&second).asks_for_refresh);
}

#[test]
fn a_family_in_one_store_folder_hides_nothing_in_another() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    let [first, second] = ["first", "second"].map(|name| at(&ctx, &dir.path().join(name)));
    add(&first, &conversation("top-0003"));
    // The other folder holds a conversation with this ID too, which has no parent.
    add(
        &first,
        &Conversation {
            native: Some(parent("top-0003")),
            ..conversation("middle-0002")
        },
    );
    add(
        &first,
        &Conversation {
            native: Some(parent("middle-0002")),
            ..conversation("near-0004")
        },
    );
    add(&second, &conversation("middle-0002"));
    add(
        &second,
        &Conversation {
            native: Some(parent("middle-0002")),
            ..conversation("far-0005")
        },
    );
    let stores = Stores {
        antigravity: vec![second.roots.antigravity_data],
        ..Stores::default()
    };
    let both = first.with_stores(stores);
    refreshed(&listing(&both, &["elsewhere-0008"], &[]));
    let store = Store {
        _dir: dir,
        ctx: both,
    };
    let before = store.ids("sessions");
    assert!(
        ["far-0005", "near-0004"]
            .iter()
            .all(|id| before.contains(&(*id).into()))
    );

    forgotten(&store.listing(&["top-0003"]));

    let kept = store.ids("sessions");
    assert!(kept.contains(&"far-0005".to_owned()), "{kept:?}");
    assert!(!kept.contains(&"near-0004".to_owned()), "{kept:?}");
}

#[test]
fn an_index_filled_without_the_list_counts_as_clear_only_after_a_run_with_it() {
    let store = rooted();
    index_all(&store.ctx);
    let listing = store.listing(&["top-0003"]);

    assert_eq!(forgotten(&listing).removed, 1);
    assert!(store.holds(RARE));
    assert_eq!(checked(&listing), NOT_CLEARED);
    assert_eq!(searched(&listing).ids, ids(&["open-0009"]));
    index_all(&listing);

    assert!(!store.holds(RARE));
    assert_eq!(checked(&listing), ForgetCheck::clear());
}

#[test]
fn a_partly_readable_session_does_not_keep_the_check_from_becoming_clear() {
    let store = rooted();
    Connection::open(database(&store.ctx, "open-0009"))
        .unwrap()
        .execute(
            "INSERT INTO steps(idx,step_type,status,metadata,step_payload,step_format)
             SELECT 1,step_type,99,metadata,step_payload,step_format FROM steps",
            [],
        )
        .unwrap();
    // Slugline withholds the links of a database with a later time.
    let later = SystemTime::now() + Duration::from_secs(3600);
    set_mtime(&database(&store.ctx, "open-0009"), later);
    assert!(refreshed(&store.ctx).incomplete);
    let listing = store.listing(&["top-0003"]);
    forgotten(&listing);
    assert_eq!(checked(&listing), NOT_CLEARED);

    assert!(refreshed(&listing).incomplete);

    assert_eq!(store.rows(), [] as [&str; 0]);
    assert_eq!(checked(&listing), ForgetCheck::clear());
    assert!(store.ids("entries").contains(&"open-0009".to_owned()));
    set_mtime(
        &database(&store.ctx, "open-0009"),
        later + Duration::from_secs(1),
    );
    assert_eq!(clearings_of(&listing), 0);
}

#[test]
fn sessions_taken_over_from_a_narrower_list_count_as_judged_under_the_current_one() {
    let store = with(&[conversation("open-0009"), conversation("top-0003")]);
    let later = SystemTime::now() + Duration::from_secs(3600);
    set_mtime(&database(&store.ctx, "open-0009"), later);
    index_all(&store.listing(&["elsewhere-0008"]));
    let wider = store.listing(&["elsewhere-0008", "top-0003"]);
    forgotten(&wider);
    assert_eq!(store.rows(), [] as [&str; 0]);
    assert_eq!(checked(&wider), NOT_CLEARED);

    let stats = refreshed(&wider).data.unwrap();

    assert_eq!((stats.reused, stats.reparsed), (1, 0));
    assert_eq!(checked(&wider), ForgetCheck::clear());
}

#[test]
fn a_list_that_grows_by_other_entries_needs_no_run_after_forget() {
    let store = rooted();
    index_all(&store.ctx);
    let key = "claude:other-0007".parse().unwrap();
    let list = Exclusions::new([key].into(), ["/fixture/held".into()]).unwrap();
    let listing = store.ctx.with_exclusions(list);

    forgotten(&listing);

    assert_eq!(checked(&listing), ForgetCheck::clear());
}

#[test]
fn callers_with_a_wider_and_a_narrower_list_can_take_turns() {
    let store = family();
    let narrow = store.listing(&["elsewhere-0008"]);
    let wide = store.listing(&["elsewhere-0008", "absent-0007"]);
    for _ in 0..3 {
        index_all(&wide);
        assert_eq!(checked(&wide), ForgetCheck::clear());
        index_all(&narrow);
        assert_eq!(checked(&narrow), ForgetCheck::clear());
        assert_eq!(checked(&wide), ForgetCheck::clear());
    }
}

#[test]
fn text_of_a_conversation_that_can_no_longer_be_read_is_cleared() {
    let store = rooted();
    index_all(&store.ctx);
    let listing = store.listing(&["top-0003"]);
    break_database(&store.ctx, "leaf-0001");

    assert!(refreshed(&listing).incomplete);

    assert!(!store.holds(RARE));
    assert_eq!(checked(&listing), ForgetCheck::clear());
    assert_eq!(clearings_of(&listing), 0);
}

#[test]
fn a_title_that_can_no_longer_be_read_is_cleared() {
    let store = rooted();
    entitle(&store.ctx, "leaf-0001", Some(MARKER));
    break_database(&store.ctx, "leaf-0001");
    refreshed(&store.ctx);
    assert!(store.holds(RARE));
    let listing = store.listing(&["top-0003"]);
    forgotten(&listing);

    assert!(refreshed(&listing).incomplete);

    assert_eq!(checked(&listing), ForgetCheck::clear());
    assert!(!store.holds(RARE));
}

#[test]
fn a_judged_conversation_that_becomes_unreadable_does_not_clear_the_index() {
    let store = with(&[conversation("open-0009")]);
    let listing = store.listing(&["top-0003"]);
    index_all(&listing);
    for _ in 0..2 {
        break_database(&store.ctx, "open-0009");
        assert_eq!(clearings_of(&listing), 0);
        assert_eq!(store.ids("entries"), [] as [&str; 0]);
        remove(&store.ctx, "open-0009");
        add(&store.ctx, &conversation("open-0009"));
        assert_eq!(clearings_of(&listing), 0);
        assert_eq!(store.ids("entries"), ["open-0009"]);
    }
}

#[test]
fn a_conversation_that_never_can_be_read_does_not_clear_the_index_again() {
    let store = with(&[conversation("open-0009")]);
    let listing = store.listing(&["top-0003"]);
    index_all(&listing);
    damage_steps(&store.ctx, "open-0009");

    let clearings: Vec<_> = (0..4).map(|_| clearings_of(&listing)).collect();

    assert_eq!(clearings, [0, 0, 0, 0]);
    let status: String = store
        .index()
        .query_row("SELECT status FROM sources WHERE id='open-0009'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(status, "failed");
}

#[test]
fn a_failed_read_judges_nothing() {
    let store = rooted();
    let listing = store.listing(&["top-0003"]);
    index_all(&listing);
    let (policy, list): (String, String) = store
        .index()
        .query_row("SELECT policy,exclusions FROM policies", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .unwrap();
    index_all(&store.ctx);
    // An older build, or a run that was stopped, leaves the old text behind like this.
    store.edit(&format!(
        "INSERT OR IGNORE INTO policies VALUES('{policy}','{list}');
         UPDATE sources SET policy='{policy}';
         UPDATE sources SET status='failed' WHERE id='leaf-0001'"
    ));
    forgotten(&listing);

    assert!(store.holds(RARE));
    assert_eq!(checked(&listing), NOT_CLEARED);
    break_database(&store.ctx, "leaf-0001");
    refreshed(&listing);
    assert_eq!(checked(&listing), ForgetCheck::clear());
    assert!(!store.holds(RARE));
}

#[test]
fn text_that_a_run_without_a_list_can_no_longer_read_is_cleared() {
    let store = rooted();
    // Indexing the listed conversation itself or losing a title would clear the index anyway.
    remove(&store.ctx, "top-0003");
    entitle(&store.ctx, "leaf-0001", None);
    let listing = store.listing(&["top-0003"]);
    index_all(&listing);
    index_all(&store.ctx);
    assert!(store.holds(RARE));
    break_database(&store.ctx, "leaf-0001");
    assert!(refreshed(&store.ctx).incomplete);

    assert!(refreshed(&listing).incomplete);

    assert_eq!(checked(&listing), ForgetCheck::clear());
    assert!(!store.holds(RARE));
}

#[test]
fn links_without_a_session_do_not_outlive_a_new_one() {
    let store = with(&[conversation("open-0009"), conversation("leaf-0001")]);
    index_all(&store.listing(&["elsewhere-0008"]));
    store.delete_sources("'leaf-0001'");
    assert!(store.rows().contains(&"leaf-0001".to_owned()));
    store.rewrite("leaf-0001", "top-0003", MARKER);
    index_all(&store.ctx);
    let listing = store.listing(&["top-0003"]);

    forgotten(&listing);

    assert!(store.holds(RARE));
    assert_eq!(checked(&listing), NOT_CLEARED);
}

#[test]
fn an_unreadable_database_does_not_keep_the_text_of_a_hidden_conversation() {
    let store = rooted();
    index_all(&store.ctx);
    let listing = store.listing(&["top-0003"]);
    break_database(&store.ctx, "open-0009");

    assert!(refreshed(&listing).incomplete);

    assert!(!store.holds(RARE));
    assert_eq!(checked(&listing), ForgetCheck::clear());
    assert_eq!(clearings_of(&listing), 0);
}

#[test]
fn an_unreadable_database_does_not_keep_a_conversation_that_became_hidden() {
    let store = with(&[
        conversation("open-0009"),
        Conversation {
            text: MARKER,
            ..conversation("leaf-0001")
        },
    ]);
    let listing = store.listing(&["top-0003"]);
    index_all(&listing);
    assert!(store.holds(RARE));
    store.rewrite("leaf-0001", "top-0003", "words");
    break_database(&store.ctx, "open-0009");

    assert!(refreshed(&listing).incomplete);

    assert!(!store.holds(RARE));
    assert_eq!(checked(&listing), ForgetCheck::clear());
}

#[test]
fn links_read_before_the_indexed_text_do_not_count_as_its_ancestry() {
    let store = with(&[conversation("open-0009"), conversation("leaf-0001")]);
    index_all(&store.listing(&["elsewhere-0008"]));
    store.rewrite("leaf-0001", "top-0003", MARKER);
    index_all(&store.ctx);
    let listing = store.listing(&["top-0003"]);

    forgotten(&listing);

    assert!(store.holds(RARE));
    assert_eq!(checked(&listing), NOT_CLEARED);
    index_all(&listing);
    assert!(!store.holds(RARE));
    assert_eq!(checked(&listing), ForgetCheck::clear());
    assert_eq!(store.rows(), ["open-0009"]);
}

/// Rewrites a conversation once the run has read its links.
struct Rewriting<'a>(&'a Store, Once);

impl Observer for Rewriting<'_> {
    fn observe(&self, event: RefreshEvent) {
        if matches!(event, RefreshEvent::Started(_)) {
            self.1
                .call_once(|| self.0.rewrite("leaf-0001", "top-0003", MARKER));
        }
    }
}

#[test]
fn links_of_a_database_that_changed_during_the_run_are_not_stored() {
    let store = with(&[conversation("leaf-0001")]);
    let rewriting = Rewriting(&store, Once::new());
    let options = RefreshOptions {
        observer: Some(&rewriting),
        ..RefreshOptions::FULL
    };
    let before = store.listing(&["elsewhere-0008"]);

    refresh(&before, &BTreeSet::from([Agent::Antigravity]), &options).unwrap();

    assert!(rewriting.1.is_completed());
    assert!(store.holds(RARE));
    assert_eq!(store.rows(), [] as [&str; 0]);
    let listing = store.listing(&["top-0003"]);
    forgotten(&listing);
    assert_eq!(checked(&listing), NOT_CLEARED);
}

#[test]
fn an_ancestor_without_a_session_leaves_the_ancestry_unknown() {
    let store = with(&[
        conversation("top-0003"),
        Conversation {
            indexed: Some("top-0003"),
            ..conversation("middle-0002")
        },
        Conversation {
            text: MARKER,
            native: Some(parent("middle-0002")),
            ..conversation("leaf-0001")
        },
    ]);
    let before = store.listing(&["elsewhere-0008"]);
    index_all(&before);
    store.delete_sources("'middle-0002'");
    let listing = store.listing(&["top-0003"]);

    forgotten(&listing);

    assert!(store.holds(RARE));
    assert_eq!(checked(&listing), NOT_CLEARED);
}

#[test]
fn stored_diagnostics_of_a_hidden_conversation_are_removed_with_it() {
    let store = rooted();
    index_all(&store.listing(&["elsewhere-0008"]));
    let transcript = store
        .ctx
        .roots
        .antigravity_data
        .join("brain/leaf-0001/transcript.jsonl");
    store.edit(&format!(
        "UPDATE refresh_runs SET diagnostics=json_array(
           json_object('agent','antigravity','source','{}','code','invalid_json','message','Line'),
           json_object('agent','antigravity','source',NULL,'code','other','message','In leaf-0001'))",
        transcript.display()
    ));

    forgotten(&store.listing(&["top-0003"]));

    assert_eq!(store.mentioning("leaf-0001"), [] as [PathBuf; 0]);
}

#[test]
fn a_store_folder_inside_another_keeps_its_own_families() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    let outer = at(&ctx, &dir.path().join("outer"));
    let inner = at(&ctx, &dir.path().join("outer/inner"));
    add(&outer, &conversation("top-0003"));
    for child in [
        Conversation {
            native: Some(root("top-0003")),
            ..conversation("middle-0002")
        },
        Conversation {
            native: Some(parent("middle-0002")),
            ..conversation("leaf-0001")
        },
    ] {
        add(&outer, &child);
    }
    add(&inner, &conversation("middle-0002"));
    let stores = Stores {
        antigravity: vec![inner.roots.antigravity_data],
        ..Stores::default()
    };
    let both = outer.with_stores(stores);
    refreshed(&listing(&both, &["elsewhere-0008"], &[]));
    let store = Store {
        _dir: dir,
        ctx: both,
    };
    assert!(store.ids("sessions").contains(&"leaf-0001".to_owned()));

    forgotten(&store.listing(&["top-0003"]));

    assert!(!store.ids("sessions").contains(&"leaf-0001".to_owned()));
}

#[test]
fn a_search_during_a_pending_rebuild_does_not_ask_for_a_refresh() {
    let store = family();
    let listing = store.listing(&["elsewhere-0008"]);
    index_all(&listing);
    store.edit("UPDATE settings SET coverage_pending='full'");

    assert!(!searched(&listing).asks_for_refresh);
}
