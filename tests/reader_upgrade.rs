#[allow(dead_code)]
mod support;

use rusqlite::{Connection, params};
use serde_json::json;
use slimetrail::{index::DATABASE, *};
use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    time::Duration,
};
use support::{
    RefreshSpy, antigravity_native, lines, place, proto_bytes, proto_number, search_options,
    summaries, write,
};

const CLEARED: u64 = 5;
const SECONDS: u64 = 1_786_356_001;
const CLEARED_REASON: &str =
    "Could not fully verify 1 Antigravity native steps: 1 content cleared by Antigravity";
const OLD_REASON: &str = "Could not fully verify 1 Antigravity native steps: 1 unknown step status";

fn conversation(ctx: &Context, id: &str) -> PathBuf {
    ctx.roots
        .antigravity_data
        .join("conversations")
        .join(format!("{id}.db"))
}

/// A conversation whose second step Antigravity has emptied, with the answer left in its transcript.
fn cleared(ctx: &Context, id: &str, exported: Option<&str>) {
    let database = antigravity_native(ctx, &summaries(ctx), id, "question", None, None);
    let metadata = proto_bytes(1, proto_number(1, SECONDS));
    let payload = [
        proto_number(1, 15),
        proto_number(4, CLEARED),
        proto_bytes(5, &metadata),
        proto_bytes(20, []),
    ]
    .concat();
    Connection::open(database)
        .unwrap()
        .execute(
            "INSERT INTO steps(idx,step_type,status,metadata,step_payload,step_format) VALUES(1,15,?,?,?,0)",
            params![CLEARED, metadata, payload],
        )
        .unwrap();
    if let Some(text) = exported {
        let log = ctx.roots.antigravity_data.join(format!(
            "brain/{id}/.system_generated/logs/transcript_full.jsonl"
        ));
        fs::create_dir_all(log.parent().unwrap()).unwrap();
        let record = json!({
            "step_index": 1, "type": "PLANNER_RESPONSE", "source": "MODEL", "status": "DONE",
            "created_at": "2026-08-10T10:00:01Z", "content": text,
        });
        write(&log, &lines(&[record]));
    }
}

fn store(dir: &Path) -> Context {
    let ctx = support::context(dir);
    cleared(&ctx, "restorable-0001", Some("restoredword"));
    cleared(&ctx, "lost-0002", None);
    cleared(&ctx, "secret-0003", Some("restoredword"));
    place(&ctx, Agent::Antigravity, "whole-0004", "words");
    place(&ctx, Agent::Claude, "whole-0005", "words");
    let broken = place(&ctx, Agent::Claude, "broken-0006", "words")
        .files
        .remove(0);
    let text = fs::read_to_string(&broken).unwrap();
    write(&broken, &format!("{text}not JSON\n"));
    ctx
}

fn index_all(ctx: &Context) -> Envelope<IndexStats> {
    refresh(ctx, &BTreeSet::new(), &RefreshOptions::FULL).unwrap()
}

/// Reparsed and reused sessions.
fn counts(done: &Envelope<IndexStats>) -> (u64, u64) {
    let stats = done.data.as_ref().unwrap();
    (stats.reparsed, stats.reused)
}

fn antigravity_reasons(done: &Envelope<IndexStats>) -> Vec<&str> {
    done.diagnostics
        .iter()
        .filter(|d| d.agent == Some(Agent::Antigravity))
        .map(|d| d.message.as_str())
        .collect()
}

fn edit(ctx: &Context, sql: &str) {
    Connection::open(ctx.index_dir.join(DATABASE))
        .unwrap()
        .execute_batch(&format!("PRAGMA foreign_keys=ON; {sql}"))
        .unwrap();
}

/// Turns the rows of the cleared conversations into what a build with Slugline 0.9.0 stores.
fn as_an_older_build_left_it(ctx: &Context) {
    let reason = json!([{
        "agent": "antigravity", "source": null,
        "code": "unsupported_transcript", "message": OLD_REASON,
    }]);
    edit(
        ctx,
        &format!(
            "DELETE FROM entries WHERE text='restoredword';
             UPDATE sources SET status='partial',state=NULL,diagnostics='{reason}'
             WHERE id IN ('restorable-0001','lost-0002','secret-0003');"
        ),
    );
}

fn filter() -> Filter {
    Filter {
        scope: Scope::All,
        cwd: "/fixture/project".into(),
        ..Filter::default()
    }
}

fn found(ctx: &Context, options: &RefreshOptions<'_>) -> BTreeSet<String> {
    search(ctx, &search_options("restoredword", filter()), options)
        .unwrap()
        .data
        .unwrap()
        .results
        .into_iter()
        .map(|hit| hit.session.key.id)
        .collect()
}

fn ids(expected: &[&str]) -> BTreeSet<String> {
    expected.iter().map(ToString::to_string).collect()
}

#[test]
fn only_partial_antigravity_sessions_of_an_older_reader_are_read_again_and_once() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = store(dir.path());
    index_all(&ctx);
    as_an_older_build_left_it(&ctx);

    let upgraded = index_all(&ctx);

    assert_eq!(counts(&upgraded), (3, 3));
    assert_eq!(antigravity_reasons(&upgraded), [CLEARED_REASON]);
    assert_eq!(
        found(&ctx, &RefreshOptions::QUERY),
        ids(&["restorable-0001", "secret-0003"])
    );
    let settled = index_all(&ctx);
    assert_eq!(counts(&settled), (0, 6));
    assert_eq!(antigravity_reasons(&settled), [CLEARED_REASON]);
}

#[test]
fn a_session_that_an_older_build_writes_in_between_is_read_again_once() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = store(dir.path());
    index_all(&ctx);
    edit(
        &ctx,
        "UPDATE sources SET state=NULL WHERE id='lost-0002' AND state IS NOT NULL",
    );

    assert_eq!(counts(&index_all(&ctx)), (1, 5));
    assert_eq!(counts(&index_all(&ctx)), (0, 6));
}

#[test]
fn a_partial_session_is_read_again_only_if_an_older_reader_stored_it() {
    for (name, reader, expected) in [("older", 0, (1, 5)), ("newer", 1_000_000, (0, 6))] {
        let dir = tempfile::tempdir().unwrap();
        let ctx = store(dir.path());
        index_all(&ctx);
        edit(
            &ctx,
            &format!(
                "UPDATE sources SET state=json_set(state,'$.state.reader',{reader}) WHERE id='lost-0002'"
            ),
        );

        assert_eq!(counts(&index_all(&ctx)), expected, "{name}");
    }
}

#[test]
fn a_search_finds_restored_text_before_the_index_has_it() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = store(dir.path());
    index_all(&ctx);
    as_an_older_build_left_it(&ctx);
    let spy = RefreshSpy::default();
    let options = RefreshOptions {
        observer: Some(&spy),
        ..RefreshOptions::QUERY
    };

    assert_eq!(
        found(&ctx, &options),
        ids(&["restorable-0001", "secret-0003"])
    );
    assert_eq!(spy.asked(), BTreeSet::from([Agent::Antigravity]));
}

#[test]
fn an_exact_read_returns_restored_text_before_the_index_has_it() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = store(dir.path());
    index_all(&ctx);
    as_an_older_build_left_it(&ctx);
    let mut texts = Vec::new();

    let read = entries(
        &ctx,
        &"antigravity:restorable-0001".parse().unwrap(),
        &RefreshOptions::QUERY,
        &mut |entry| {
            texts.push(entry.text);
            Ok(())
        },
    )
    .unwrap();

    assert!(!read.incomplete);
    assert_eq!(texts, ["question", "restoredword"]);
}

#[test]
fn a_listed_partial_session_stays_hidden_and_the_others_are_read_again() {
    for by_path in [false, true] {
        for known_before in [false, true] {
            let case = format!("by path: {by_path}, known before: {known_before}");
            let dir = tempfile::tempdir().unwrap();
            let ctx = store(dir.path());
            let list = if by_path {
                Exclusions::new(BTreeSet::new(), [conversation(&ctx, "secret-0003")])
            } else {
                let key = "antigravity:secret-0003".parse().unwrap();
                Exclusions::new(BTreeSet::from([key]), [])
            };
            let listing = ctx.clone().with_exclusions(list.unwrap());
            index_all(if known_before { &listing } else { &ctx });
            as_an_older_build_left_it(&ctx);

            let upgraded = index_all(&listing);

            assert_eq!(counts(&upgraded), (2, 3), "{case}");
            assert_eq!(antigravity_reasons(&upgraded), [CLEARED_REASON], "{case}");
            assert_eq!(
                found(&listing, &RefreshOptions::QUERY),
                ids(&["restorable-0001"]),
                "{case}"
            );
            let check = forget_check(&listing, Duration::from_secs(5)).unwrap();
            assert_eq!(check.data.unwrap(), ForgetCheck::clear(), "{case}");
            assert_eq!(counts(&index_all(&listing)), (0, 5), "{case}");
        }
    }
}
