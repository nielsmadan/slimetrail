use crate::support::{context_at, devin_session, devin_store, opencode_session, opencode_store};
use serde_json::{Value, json};
use slimetrail::*;
use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

pub(crate) fn context(base: &Path) -> Context {
    context_at(base).now_ms(ts("2026-11-16T12:00:00Z")).build()
}
pub(crate) fn ts(text: &str) -> i64 {
    text.parse::<jiff::Timestamp>().unwrap().as_millisecond()
}
pub(crate) fn filter(agent: Agent) -> Filter {
    Filter {
        agents: BTreeSet::from([agent]),
        cwd: "/fixture/project".into(),
        scope: Scope::All,
        ..Filter::default()
    }
}
pub(crate) fn options(query: &str) -> SearchOptions {
    SearchOptions {
        entry_filter: EntryFilter::default(),
        with_locations: false,
        filter: filter(Agent::Claude),
        query: query.into(),
        regex: false,
        case_mode: CaseMode::Insensitive,
        whole_word: false,
        sort: Sort::Score,
        max_results: 50,
        max_snippets: 3,
        context_chars: 8,
    }
}
pub(crate) const fn case_mode(sensitive: bool) -> CaseMode {
    if sensitive {
        CaseMode::Sensitive
    } else {
        CaseMode::Insensitive
    }
}
pub(crate) fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}
pub(crate) fn records(path: &Path, values: &[Value]) {
    write(
        path,
        &(values
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n"),
    );
}
pub(crate) fn claude(
    ctx: &Context,
    id: &str,
    title: Option<&str>,
    cwd: Option<&str>,
    events: &[Value],
) -> PathBuf {
    let path = ctx
        .roots
        .claude_projects
        .join(format!("project/{id}.jsonl"));
    let mut values = vec![json!({"type":"system","sessionId":id,"cwd":cwd})];
    if let Some(title) = title {
        values.push(json!({"type":"custom-title","customTitle":title}));
    }
    values.extend_from_slice(events);
    records(&path, &values);
    path
}
pub(crate) fn event(role: &str, text: &str, time: Option<&str>) -> Value {
    json!({"type":role,"timestamp":time,"message":{"content":text}})
}
pub(crate) fn supported_stores(ctx: &Context) {
    for (agent, root) in [
        (Agent::Claude, &ctx.roots.claude_projects),
        (Agent::Codex, &ctx.roots.codex_sessions),
        (Agent::Droid, &ctx.roots.droid_sessions),
        (Agent::Pi, &ctx.roots.pi_sessions),
    ] {
        write(
            &root.join(format!("project/{agent}-canonical.jsonl")),
            &fs::read_to_string(format!("tests/fixtures/jsonl/{agent}.jsonl")).unwrap(),
        );
    }
    write(
        &ctx.roots
            .cursor_projects
            .join("slug/agent-transcripts/main/main.jsonl"),
        include_str!("../fixtures/jsonl/cursor.jsonl"),
    );
    write(
        &ctx.roots.cursor_chats.join("hash/main/meta.json"),
        r#"{"cwd":"/fixture/project","title":"Cursor title","createdAtMs":1786356360000,"updatedAtMs":1786356480000}"#,
    );
    let store = devin_store(ctx);
    devin_session(&store, "main", "needle devin café 🦀");
    let store = opencode_store(ctx);
    opencode_session(&store, "main", "needle opencode café 🦀");
}
