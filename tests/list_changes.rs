#[allow(dead_code)]
mod support;
use rusqlite::{Connection, types::Value as Cell};
use serde_json::json;
use slimetrail::{index::DATABASE, *};
use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};
use support::{RefreshSpy, lines, place, set_mtime, summaries, write};

const STAMP: &str = "2026-08-10T10:00:00Z";

fn list(sessions: &[&str], paths: &[PathBuf]) -> Exclusions {
    let list = json!({"version": 1, "sessions": sessions, "paths": paths});
    Exclusions::parse(list.to_string().as_bytes()).unwrap()
}

fn index_all(ctx: &Context) -> Envelope<IndexStats> {
    refresh(ctx, &BTreeSet::new(), &RefreshOptions::FULL).unwrap()
}

fn checked(ctx: &Context) -> ForgetCheck {
    forget_check(ctx, Duration::from_secs(5))
        .unwrap()
        .data
        .unwrap()
}

fn table(ctx: &Context, sql: &str) -> Vec<Vec<Cell>> {
    let index = Connection::open(ctx.index_dir.join(DATABASE)).unwrap();
    let mut statement = index.prepare(sql).unwrap();
    let columns = statement.column_count();
    statement
        .query_map([], |row| (0..columns).map(|i| row.get(i)).collect())
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

/// Everything the index says about its sessions, apart from when and under which list they were read.
fn content(ctx: &Context) -> [Vec<Vec<Cell>>; 3] {
    [
        "SELECT agent,source,id,dependencies,fingerprint,status,recheck,diagnostics FROM sources ORDER BY 1,2",
        "SELECT agent,id,source,metadata FROM sessions ORDER BY 1,2",
        "SELECT agent,id,source,entry_index,source_id,timestamp,role,kind,origin,text FROM entries ORDER BY 1,2,3,4",
    ]
    .map(|sql| table(ctx, sql))
}

fn assert_like_a_fresh_index(ctx: &Context, told: &Envelope<IndexStats>, what: &str) {
    let fresh_dir = tempfile::tempdir().unwrap();
    let mut fresh = ctx.clone();
    fresh.index_dir = fresh_dir.path().join("index");
    let expected = index_all(&fresh);
    // An incomplete inventory does not prove that a session was deleted, so its row stays. Problems
    // of single conversations count here too.
    let antigravity_incomplete = told
        .diagnostics
        .iter()
        .any(|d| d.agent == Some(Agent::Antigravity) && d.code != "sessions_excluded");
    let kept = |row: &&Vec<Cell>| {
        let deleted = |cell: &Cell| {
            matches!(cell, Cell::Text(text) if text.starts_with('/')
                && !text.contains("#session=")
                && !Path::new(text).exists())
        };
        antigravity_incomplete
            && row[0] == Cell::Text("antigravity".into())
            && row.iter().any(deleted)
    };
    for (got, wanted) in content(ctx).iter().zip(content(&fresh)) {
        let differ: Vec<_> = got
            .iter()
            .filter(|row| !kept(row))
            .map(|row| ("stored", row))
            .filter(|(_, row)| !wanted.contains(row))
            .chain(
                wanted
                    .iter()
                    .map(|row| ("fresh", row))
                    .filter(|(_, row)| !got.contains(row)),
            )
            .collect();
        assert!(differ.is_empty(), "{what}: {differ:#?}");
    }
    let problems = |done: &Envelope<IndexStats>| {
        let mut problems: Vec<_> = done
            .diagnostics
            .iter()
            .filter(|d| d.code != "sessions_excluded")
            .map(|d| (d.code.clone(), d.source.clone(), d.message.clone()))
            .collect();
        problems.sort();
        (done.incomplete, problems)
    };
    assert_eq!(problems(told), problems(&expected), "{what}");
    let stamps = table(&fresh, "SELECT DISTINCT policy FROM sources");
    for row in table(ctx, "SELECT agent,source,policy FROM sources") {
        assert!(
            stamps.contains(&row[2..].to_vec()) || kept(&&row),
            "{what}: {row:?}"
        );
    }
    if !ctx.exclusions.is_empty() {
        assert_eq!(checked(ctx), ForgetCheck::clear(), "{what}");
    }
}

/// Slugline withholds the links of a database that was just written, so its time lies in the past.
fn settle(database: &Path, seconds: u64) {
    let time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + seconds);
    set_mtime(database, time);
}

fn native(ctx: &Context, id: &str, text: &str, parent: Option<&str>) -> PathBuf {
    let parent = parent.map(|parent| support::proto_bytes(6, parent));
    let path = support::antigravity_native(ctx, &summaries(ctx), id, text, None, parent.as_deref());
    settle(&path, 0);
    path
}

fn codex_title(ctx: &Context, id: &str, title: &str) {
    let path = &ctx.roots.codex_session_index;
    let known = fs::read_to_string(path).unwrap_or_default();
    let added = lines(&[json!({"id":id,"thread_name":title,"updated_at":STAMP})]);
    write(path, &(known + &added));
}

fn devin_child(store: &Connection, parent: &str, child: &str, node: i64, message: &str) {
    store
        .execute(
            "INSERT INTO message_nodes(session_id,node_id,parent_node_id,chat_message,created_at) VALUES(?,?,NULL,?,1)",
            (parent, node, message),
        )
        .unwrap();
    store
        .execute(
            "INSERT INTO subagent_heads VALUES(?,?,?,1)",
            (parent, child, node),
        )
        .unwrap();
}

struct Change {
    longer: Exclusions,
    shorter: Exclusions,
    /// Of the sessions that are visible under the shorter list.
    reread: u64,
    reused: u64,
}

fn check(name: &str, set_up: impl FnOnce(&Context) -> Change) {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    let change = set_up(&ctx);
    index_all(&ctx.clone().with_exclusions(change.longer));

    let ctx = ctx.with_exclusions(change.shorter);
    let done = index_all(&ctx);
    let stats = done.data.as_ref().unwrap();

    assert_eq!(
        (stats.reparsed, stats.reused),
        (change.reread, change.reused),
        "{name}: {:?}",
        done.diagnostics
    );
    assert_like_a_fresh_index(&ctx, &done, name);
}

#[test]
fn only_the_sessions_that_come_back_are_read() {
    for agent in Agent::ALL {
        check(&agent.to_string(), |ctx| {
            for id in ["back-0001", "kept-0002", "open-0003", "open-0004"] {
                place(ctx, agent, id, "words");
            }
            let entry = |id: &str| format!("{agent}:{id}");
            let (back, kept) = (entry("back-0001"), entry("kept-0002"));
            let (reread, reused) = if agent == Agent::Antigravity {
                (3, 0)
            } else {
                (1, 2)
            };
            Change {
                longer: list(&[&back, &kept], &[]),
                shorter: list(&[&kept], &[]),
                reread,
                reused,
            }
        });
    }
}

#[test]
fn an_antigravity_row_with_absent_entries_is_reused_when_the_list_shortens() {
    check("absent", |ctx| {
        for id in ["kept-0002", "open-0003"] {
            place(ctx, Agent::Antigravity, id, "words");
        }
        Change {
            longer: list(&["antigravity:absent-0001", "antigravity:kept-0002"], &[]),
            shorter: list(&["antigravity:kept-0002"], &[]),
            reread: 0,
            reused: 1,
        }
    });
}

#[test]
fn a_listed_codex_title_file_comes_back_with_its_titles() {
    check("titles", |ctx| {
        place(ctx, Agent::Codex, "open-0001", "words");
        place(ctx, Agent::Claude, "open-0002", "words");
        codex_title(ctx, "open-0001", "A title");
        Change {
            longer: list(&[], std::slice::from_ref(&ctx.roots.codex_session_index)),
            shorter: Exclusions::default(),
            reread: 1,
            reused: 1,
        }
    });
}

#[test]
fn a_listed_devin_child_changes_what_its_relatives_store() {
    check("child", |ctx| {
        let store = support::devin_store(ctx);
        support::devin_session(&store, "main", "words");
        support::devin_session(&store, "other", "words");
        devin_child(&store, "main", "helper", 2, "broken");
        Change {
            longer: list(&["devin:main/helper"], &[]),
            shorter: Exclusions::default(),
            reread: 2,
            reused: 1,
        }
    });
}

#[test]
fn listed_antigravity_summaries_come_back() {
    check("summaries", |ctx| {
        native(ctx, "open-0001", "words", None);
        Change {
            longer: list(
                &[],
                &[ctx.roots.antigravity_data.join("conversation_summaries.db")],
            ),
            shorter: Exclusions::default(),
            reread: 1,
            reused: 0,
        }
    });
}

#[derive(Debug, Clone, Copy)]
enum Hiding {
    Path,
    ForeignId,
}

#[test]
fn a_parent_that_was_hidden_without_its_child_comes_back() {
    let set_up = |ctx: &Context, by: Hiding, shorter: Exclusions| {
        let hidden = native(ctx, "hidden-0001", "words", None);
        native(ctx, "child-0002", "words", Some("hidden-0001"));
        native(ctx, "parent-0003", "words", None);
        native(ctx, "child-0004", "words", Some("parent-0003"));
        place(ctx, Agent::Antigravity, "legacy-0005", "words");
        let hiding = match by {
            Hiding::Path => list(&[], &[hidden]),
            // An ID matches file names of every agent.
            Hiding::ForeignId => list(&["claude:hidden-0001"], &[]),
        };
        Change {
            longer: hiding.union(shorter.clone()),
            shorter,
            reread: 4,
            reused: 1,
        }
    };
    for by in [Hiding::Path, Hiding::ForeignId] {
        check(&format!("{by:?}, no list"), |ctx| {
            set_up(ctx, by, Exclusions::default())
        });
        check(&format!("{by:?}, a shorter list"), |ctx| {
            set_up(ctx, by, list(&["antigravity:absent-0009"], &[]))
        });
    }
}

#[test]
fn text_that_a_list_withheld_for_want_of_ancestry_comes_back() {
    check("circular ancestry", |ctx| {
        for (id, parent) in [("loop-0001", "loop-0002"), ("loop-0002", "loop-0001")] {
            place(ctx, Agent::Antigravity, id, "words");
            shared_parent(ctx, id, parent);
        }
        native(ctx, "open-0003", "words", None);
        Change {
            longer: list(&["antigravity:absent-0009"], &[]),
            shorter: Exclusions::default(),
            reread: 3,
            reused: 0,
        }
    });
}

#[test]
fn a_child_of_an_unreadable_conversation_comes_back_with_its_text() {
    check("broken parent", |ctx| {
        native(ctx, "child-0001", "words", Some("broken-0002"));
        native(ctx, "open-0003", "words", None);
        let broken = "conversations/broken-0002.db";
        write(&ctx.roots.antigravity_data.join(broken), "not a database");
        Change {
            longer: list(&["antigravity:absent-0009"], &[]),
            shorter: Exclusions::default(),
            reread: 3,
            reused: 0,
        }
    });
}

fn shared_parent(ctx: &Context, id: &str, parent: &str) {
    summaries(ctx)
        .execute(
            "INSERT INTO conversation_parents VALUES(?1,?2)",
            (id, parent),
        )
        .unwrap();
}

fn archived(ctx: &Context, id: &str, parent: &str) {
    let live = place(ctx, Agent::Antigravity, id, "words");
    let archive = ctx.roots.archive.as_ref().unwrap();
    fs::create_dir_all(archive).unwrap();
    fs::rename(&live.files[0], archive.join(format!("{id}.jsonl"))).unwrap();
    fs::remove_file(&live.files[1]).unwrap();
    let summaries = summaries(ctx);
    summaries
        .execute(
            "DELETE FROM conversation_summaries WHERE conversation_id=?1",
            [id],
        )
        .unwrap();
    shared_parent(ctx, id, parent);
}

#[test]
fn an_archived_copy_has_the_parent_that_the_current_list_gives_it() {
    let set_up = |ctx: &Context| {
        archived(ctx, "child-0002", "parent-0001");
        native(ctx, "open-0003", "words", None);
        native(ctx, "parent-0001", "words", None)
    };
    check("no list", |ctx| {
        set_up(ctx);
        Change {
            longer: list(&["antigravity:absent-0008"], &[]),
            shorter: Exclusions::default(),
            reread: 1,
            reused: 2,
        }
    });
    check("a parent that comes back", |ctx| {
        let parent = set_up(ctx);
        Change {
            longer: list(&["antigravity:absent-0008"], &[parent]),
            shorter: list(&["antigravity:absent-0008"], &[]),
            reread: 3,
            reused: 0,
        }
    });
    check("another list that hides the summaries", |ctx| {
        set_up(ctx);
        let summaries = ctx.roots.antigravity_data.join("conversation_summaries.db");
        Change {
            longer: list(&["antigravity:absent-0008"], &[]),
            shorter: list(&["antigravity:absent-0009"], &[summaries]),
            reread: 3,
            reused: 0,
        }
    });
}

#[test]
fn an_archived_copy_loses_its_parent_when_the_index_folder_is_listed() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    archived(&ctx, "child-0002", "parent-0001");
    let parent_under = |index_dir: &Path, exclusions| {
        let mut ctx = ctx.clone().with_exclusions(exclusions);
        ctx.index_dir = index_dir.to_path_buf();
        index_all(&ctx);
        table(
            &ctx,
            "SELECT json_extract(metadata,'$.parent') FROM sessions",
        )
    };
    let known = || list(&["antigravity:absent-0008"], &[]);
    let folder = dir.path().join("indexes");
    let hiding = || list(&["antigravity:absent-0009"], std::slice::from_ref(&folder));
    let used = folder.join("used");

    let with_parent = parent_under(&used, known());
    let after_the_change = parent_under(&used, hiding());

    assert_ne!(with_parent, after_the_change);
    assert_eq!(after_the_change, [[Cell::Null]]);
    assert_eq!(
        after_the_change,
        parent_under(&folder.join("fresh"), hiding())
    );
}

#[test]
fn an_append_checkpoint_from_a_longer_list_is_resumed() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    let file = place(&ctx, Agent::Claude, "open-0001", "first")
        .files
        .remove(0);
    let longer = ctx
        .clone()
        .with_exclusions(list(&["claude:absent-0009"], &[]));
    index_all(&longer);
    let append = |text: &str| {
        let known = fs::read_to_string(&file).unwrap();
        let added = json!({"type":"user","sessionId":"open-0001","uuid":text,"timestamp":STAMP,"message":{"role":"user","content":text}});
        write(&file, &(known + &lines(&[added])));
    };

    append("second");
    refresh(&longer, &BTreeSet::new(), &RefreshOptions::QUERY).unwrap();
    append("third");
    // Reading the whole file again would restore the text.
    Connection::open(ctx.index_dir.join(DATABASE))
        .unwrap()
        .execute("UPDATE entries SET text='kept' WHERE entry_index=0", [])
        .unwrap();
    index_all(&ctx);

    let texts = table(&ctx, "SELECT text FROM entries ORDER BY entry_index");
    let expected = ["kept", "second", "third"].map(|text| vec![Cell::Text(text.into())]);
    assert_eq!(texts, expected);
}

#[test]
fn a_session_that_came_back_is_reported_to_the_list_that_names_it() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    place(&ctx, Agent::Claude, "back-0001", "words");
    place(&ctx, Agent::Claude, "open-0002", "words");
    let longer = ctx
        .clone()
        .with_exclusions(list(&["claude:back-0001"], &[]));
    index_all(&longer);
    assert_eq!(checked(&longer), ForgetCheck::clear());

    index_all(&ctx);

    assert_eq!(checked(&longer), ForgetCheck::holds(1));
}

#[test]
fn a_partial_session_is_reused_with_its_diagnostics() {
    for agent in [Agent::Claude, Agent::Codex, Agent::Droid, Agent::Pi] {
        check(&agent.to_string(), |ctx| {
            place(ctx, agent, "open-0001", "words");
            let broken = place(ctx, agent, "broken-0002", "words").files.remove(0);
            let text = fs::read_to_string(&broken).unwrap();
            write(&broken, &format!("{text}not JSON\n"));
            Change {
                longer: list(&[&format!("{agent}:absent-0009")], &[]),
                shorter: Exclusions::default(),
                reread: 0,
                reused: 2,
            }
        });
    }
}

#[test]
fn a_search_under_a_shorter_list_reads_nothing_again() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    for agent in Agent::ALL {
        place(&ctx, agent, "open-0001", "words");
    }
    let absent = Agent::ALL.map(|agent| format!("{agent}:absent-0009"));
    index_all(
        &ctx.clone()
            .with_exclusions(list(&absent.each_ref().map(String::as_str), &[])),
    );

    let spy = RefreshSpy::default();
    let options = RefreshOptions {
        observer: Some(&spy),
        ..RefreshOptions::QUERY
    };
    let filter = Filter {
        scope: Scope::All,
        cwd: "/fixture/project".into(),
        ..Filter::default()
    };
    let found = search(&ctx, &support::search_options("words", filter), &options).unwrap();

    assert_eq!(found.data.unwrap().results.len(), Agent::ALL.len());
    assert_eq!(spy.asked(), BTreeSet::new());
}

/// A small xorshift generator, so that a failing seed can be run again.
struct Random(u64);

impl Random {
    fn below(&mut self, limit: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        usize::try_from(self.0 % limit as u64).unwrap()
    }

    fn pick<'a, T>(&mut self, from: &'a [T]) -> &'a T {
        &from[self.below(from.len())]
    }
}

const NAMES: [&str; 5] = ["one-0001", "two-0002", "tri-0003", "for-0004", "fiv-0005"];

struct World {
    ctx: Context,
    random: Random,
    clock: u64,
    /// If set, every run has a list: a run without one stores an archived copy without its parent.
    archives: bool,
}

impl World {
    fn database(&self, agent: Agent) -> Option<Connection> {
        let path = match agent {
            Agent::Devin => &self.ctx.roots.devin_sessions_db,
            Agent::Opencode => &self.ctx.roots.opencode_db,
            _ => return None,
        };
        path.exists().then(|| Connection::open(path).unwrap())
    }

    fn conversation(&self, folder: &str, name: &str) -> PathBuf {
        self.ctx.roots.antigravity_data.join(folder).join(name)
    }

    fn delete(&self, agent: Agent, id: &str) {
        let ctx = &self.ctx;
        if let Some(store) = self.database(agent) {
            let tables: &[(&str, &str)] = if agent == Agent::Devin {
                &[
                    ("sessions", "id"),
                    ("message_nodes", "session_id"),
                    ("subagent_heads", "session_id"),
                ]
            } else {
                &[("session_v2", "id"), ("session_message", "session_id")]
            };
            for (table, column) in tables {
                store
                    .execute(&format!("DELETE FROM {table} WHERE {column}=?1"), [id])
                    .unwrap();
            }
        }
        if agent == Agent::Antigravity && ctx.roots.antigravity_data.exists() {
            for table in ["conversation_summaries", "conversation_parents"] {
                summaries(ctx)
                    .execute(
                        &format!("DELETE FROM {table} WHERE conversation_id=?1"),
                        [id],
                    )
                    .unwrap();
            }
            for extension in ["db", "pb"] {
                let _ = fs::remove_file(
                    self.conversation("conversations", &format!("{id}.{extension}")),
                );
            }
            let _ = fs::remove_dir_all(self.conversation("brain", id));
            let archive = ctx.roots.archive.as_ref().unwrap();
            let _ = fs::remove_file(archive.join(format!("{id}.jsonl")));
        }
        let root = match agent {
            Agent::Claude => Some(&ctx.roots.claude_projects),
            Agent::Codex => Some(&ctx.roots.codex_sessions),
            Agent::Droid => Some(&ctx.roots.droid_sessions),
            Agent::Pi => Some(&ctx.roots.pi_sessions),
            Agent::Cursor => Some(&ctx.roots.cursor_projects),
            _ => None,
        };
        if let Some(root) = root {
            let _ = fs::remove_dir_all(root.join(format!("app-{id}")));
        }
        if agent == Agent::Cursor {
            let _ = fs::remove_dir_all(ctx.roots.cursor_chats.join("hash").join(id));
        }
    }

    /// One of the names after `id`, so that no conversation is its own ancestor.
    fn parent_for(&mut self, id: &str) -> Option<&'static str> {
        let later = NAMES.iter().position(|name| *name == id).unwrap() + 1;
        (later < NAMES.len()).then(|| *self.random.pick(&NAMES[later..]))
    }

    fn change_a_session(&mut self) {
        let agent = *self.random.pick(&Agent::ALL);
        let id = *self.random.pick(&NAMES);
        self.delete(agent, id);
        self.clock += 1;
        let text = format!("words {}", self.clock);
        match (agent, self.random.below(5)) {
            (_, 0) => {}
            (Agent::Antigravity, 1) if self.archives => {
                let parent = self.parent_for(id).unwrap_or("absent-0009");
                archived(&self.ctx, id, parent);
            }
            (Agent::Antigravity, 1..=3) => {
                let parent = self.parent_for(id).filter(|_| self.random.below(3) > 0);
                let blob = parent.map(|parent| support::proto_bytes(6, parent));
                let indexed = parent.filter(|_| self.random.below(3) == 0);
                let path = support::antigravity_native(
                    &self.ctx,
                    &summaries(&self.ctx),
                    id,
                    &text,
                    indexed,
                    blob.as_deref(),
                );
                if self.random.below(8) == 0 {
                    write(&path, "not a database");
                }
                settle(&path, self.clock);
            }
            (Agent::Claude | Agent::Codex | Agent::Droid | Agent::Pi, 1) => {
                let file = place(&self.ctx, agent, id, &text).files.remove(0);
                let known = fs::read_to_string(&file).unwrap();
                write(&file, &format!("{known}not JSON\n"));
            }
            (Agent::Codex, 2) => {
                place(&self.ctx, agent, id, &text);
                codex_title(&self.ctx, id, &text);
            }
            (Agent::Devin, 1..=2) => {
                place(&self.ctx, agent, id, &text);
                devin_child(&self.database(agent).unwrap(), id, "helper", 2, "broken");
            }
            _ => {
                place(&self.ctx, agent, id, &text);
            }
        }
    }

    fn entries(&self) -> (Vec<String>, Vec<PathBuf>) {
        let roots = &self.ctx.roots;
        let mut sessions: Vec<_> = Agent::ALL
            .iter()
            .flat_map(|agent| NAMES.map(|id| format!("{agent}:{id}")))
            .collect();
        sessions.extend(NAMES.map(|id| format!("devin:{id}/helper")));
        let mut paths = vec![
            roots.codex_session_index.clone(),
            self.conversation("", "conversation_summaries.db"),
            self.conversation("", "history.jsonl"),
            roots.cursor_chats.clone(),
        ];
        paths.extend(NAMES.iter().flat_map(|id| {
            [
                self.conversation("conversations", &format!("{id}.db")),
                self.conversation("brain", id),
                roots.claude_projects.join(format!("app-{id}")),
                roots.codex_sessions.join(format!("app-{id}/{id}.jsonl")),
                roots.cursor_chats.join("hash").join(id),
            ]
        }));
        (sessions, paths)
    }

    fn some_list(&mut self) -> Exclusions {
        let (sessions, paths) = self.entries();
        let ids: Vec<&str> = (0..self.random.below(4))
            .map(|_| self.random.pick(&sessions).as_str())
            .chain(self.archives.then_some("claude:absent-0009"))
            .collect();
        let paths: Vec<_> = (0..self.random.below(4))
            .map(|_| self.random.pick(&paths).clone())
            .collect();
        list(&ids, &paths)
    }
}

fn compare_random_histories(seeds: std::ops::Range<u64>, steps: usize) {
    for seed in seeds {
        let dir = tempfile::tempdir().unwrap();
        let mut world = World {
            ctx: support::context(dir.path()),
            random: Random(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1),
            clock: 0,
            archives: seed % 2 == 1,
        };
        for _ in 0..25 {
            world.change_a_session();
        }
        let mut lists = [world.some_list(), world.some_list(), world.some_list()];
        if !world.archives {
            lists[2] = Exclusions::default();
        }
        let mut reused = 0;
        for step in 0..steps {
            for _ in 0..world.random.below(3) {
                world.change_a_session();
            }
            let turn = world.random.below(lists.len());
            if world.random.below(4) == 0 && !lists[turn].is_empty() {
                lists[turn] = world.some_list();
            }
            let ctx = world.ctx.clone().with_exclusions(lists[turn].clone());
            let done = index_all(&ctx);
            reused += done.data.as_ref().unwrap().reused;
            assert_like_a_fresh_index(
                &ctx,
                &done,
                &format!("seed {seed}, step {step}, {:?}", lists[turn].entries()),
            );
        }
        assert!(reused > 0, "seed {seed}");
    }
}

#[test]
fn changing_lists_leave_the_index_like_a_fresh_one() {
    compare_random_histories(0..2, 8);
}

/// Leaves clearing to somebody else, who never does it.
#[derive(Default)]
struct Elsewhere(RefreshSpy);

impl Observer for Elsewhere {
    fn observe(&self, _: RefreshEvent) {}
    fn start_clearing(&self, _: &Context) -> bool {
        true
    }
    fn search_needs_refresh(&self, ctx: &Context, agents: &BTreeSet<Agent>) {
        self.0.search_needs_refresh(ctx, agents);
    }
}

#[test]
fn conversations_last_kept_under_another_list_come_from_the_index_while_a_drop_is_cleared() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    native(&ctx, "conv-0001", "words", None);
    native(&ctx, "conv-0002", "words", None);
    let gone = place(&ctx, Agent::Claude, "gone-0003", "words").folder;
    let folder = [dir.path().join("quarantine")];
    let refs = ["antigravity:absent-0008", "antigravity:absent-0009"];
    let longer = ctx.clone().with_exclusions(list(&refs, &folder));
    let shorter = ctx.with_exclusions(list(&refs[..1], &folder));
    index_all(&longer);
    fs::remove_dir_all(gone).unwrap();
    let ask = |ctx: &Context| {
        let observer = Elsewhere::default();
        let options = RefreshOptions {
            observer: Some(&observer),
            ..RefreshOptions::QUERY
        };
        let filter = Filter {
            scope: Scope::All,
            ..Filter::default()
        };
        let found = sessions(ctx, &filter, &options).unwrap();
        assert!(found.diagnostics.iter().any(|d| d.code == "index_clearing"));
        let folders = found.data.unwrap().into_iter().map(|session| session.cwd);
        (folders.collect::<Vec<_>>(), observer.0.asked())
    };
    ask(&longer);
    Connection::open(longer.index_dir.join(DATABASE))
        .unwrap()
        .execute(
            "UPDATE sessions SET metadata=json_set(metadata,'$.cwd','/from/index')",
            [],
        )
        .unwrap();

    let (folders, asked) = ask(&shorter);

    assert_eq!(
        folders,
        [Some("/from/index".into()), Some("/from/index".into())]
    );
    assert_eq!(asked, BTreeSet::from([Agent::Antigravity]));
}
