#[allow(dead_code)]
mod support;
use serde_json::{Value, json};
use slimetrail::{
    Agent, Context, Entry, Kind, RefreshOptions, SessionKey, TailOptions, entries, tail,
};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
};

fn key(agent: Agent, id: &str) -> SessionKey {
    SessionKey {
        agent,
        id: id.into(),
    }
}

fn options(max_entries: usize, kinds: &[Kind]) -> TailOptions {
    TailOptions {
        max_entries,
        kinds: kinds.iter().copied().collect(),
    }
}

fn write(path: &Path, records: &[Value]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(
        path,
        records
            .iter()
            .map(|record| record.to_string() + "\n")
            .collect::<String>(),
    )
    .unwrap();
}

fn claude_records(id: &str, turns: usize) -> Vec<Value> {
    (0..turns)
        .flat_map(|turn| {
            [
                json!({"type":"user","sessionId":id,"cwd":"/fixture/project","uuid":format!("u{turn}"),"message":{"role":"user","content":format!("question {turn}")}}),
                json!({"type":"assistant","sessionId":id,"uuid":format!("a{turn}"),"message":{"role":"assistant","content":[{"type":"text","text":format!("answer {turn}")},{"type":"tool_use","id":format!("t{turn}"),"name":"Bash","input":{"command":format!("echo {turn}")}}]}}),
            ]
        })
        .collect()
}

fn claude_session(ctx: &Context, id: &str, turns: usize) -> PathBuf {
    let path = ctx
        .roots
        .claude_projects
        .join(format!("-fixture-project/{id}.jsonl"));
    write(&path, &claude_records(id, turns));
    path
}

fn codex_records(id: &str, text: &str) -> Vec<Value> {
    vec![
        json!({"type":"session_meta","payload":{"id":id,"cwd":"/fixture/project"}}),
        json!({"type":"response_item","timestamp":"2026-11-01T10:00:00Z","payload":{"type":"message","role":"user","content":text}}),
    ]
}

fn summary(entries: &[Entry]) -> Vec<(u64, Kind, String)> {
    entries
        .iter()
        .map(|entry| (entry.index, entry.kind, entry.text.clone()))
        .collect()
}

#[test]
fn tail_returns_the_last_entries_with_the_positions_entries_reports() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    claude_session(&ctx, "main", 4);
    let target = key(Agent::Claude, "main");
    let mut all = Vec::new();
    entries(&ctx, &target, &RefreshOptions::QUERY, &mut |entry| {
        all.push(entry);
        Ok(())
    })
    .unwrap();

    let result = tail(&ctx, &target, &options(3, &[])).unwrap();

    assert!(!result.incomplete, "{:?}", result.diagnostics);
    let data = result.data.unwrap();
    assert_eq!(data.session.key, target);
    assert_eq!(summary(&data.entries), summary(&all[all.len() - 3..]));
}

#[test]
fn kind_filter_selects_the_last_entries_of_those_kinds() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    claude_session(&ctx, "main", 3);

    let data = tail(
        &ctx,
        &key(Agent::Claude, "main"),
        &options(2, &[Kind::Message]),
    )
    .unwrap()
    .data
    .unwrap();

    let texts: Vec<_> = data.entries.iter().map(|e| e.text.as_str()).collect();
    assert_eq!(texts, ["question 2", "answer 2"]);
}

#[test]
fn a_short_session_returns_every_entry() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    claude_session(&ctx, "main", 1);

    let data = tail(&ctx, &key(Agent::Claude, "main"), &options(50, &[]))
        .unwrap()
        .data
        .unwrap();

    assert_eq!(
        data.entries.iter().map(|e| e.index).collect::<Vec<_>>(),
        [0, 1, 2]
    );
}

#[test]
fn an_unreadable_unrelated_transcript_leaves_the_tail_complete() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    claude_session(&ctx, "main", 1);
    let other = claude_session(&ctx, "other", 1);
    fs::set_permissions(&other, fs::Permissions::from_mode(0o000)).unwrap();
    let target = key(Agent::Claude, "main");

    let result = tail(&ctx, &target, &options(1, &[])).unwrap();
    fs::set_permissions(&other, fs::Permissions::from_mode(0o600)).unwrap();

    assert!(!result.incomplete, "{:?}", result.diagnostics);
    assert_eq!(result.data.unwrap().session.key, target);
}

#[test]
fn a_session_whose_file_name_lacks_its_id_is_found_by_reading_every_header() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    write(
        &ctx.roots
            .pi_sessions
            .join("2026-11-01T10-00-00_parent/reviewer/run-1/session.jsonl"),
        &[
            json!({"type":"session","id":"child","cwd":"/fixture/project","parentSessionId":"parent"}),
            json!({"type":"message","id":"m1","message":{"role":"user","content":"child question"}}),
        ],
    );

    let result = tail(&ctx, &key(Agent::Pi, "child"), &options(5, &[])).unwrap();

    assert!(!result.incomplete, "{:?}", result.diagnostics);
    let data = result.data.unwrap();
    assert_eq!(data.entries.last().unwrap().text, "child question");
}

#[test]
fn a_live_rollout_wins_over_its_archived_copy() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    let name = "rollout-2026-11-01T10-00-00-thread.jsonl";
    let live = ctx.roots.codex_sessions.join("2026/11/01").join(name);
    write(&live, &codex_records("thread", "live text"));
    write(
        &ctx.roots.codex_archived_sessions.join(name),
        &codex_records("thread", "archived text"),
    );

    let data = tail(&ctx, &key(Agent::Codex, "thread"), &options(1, &[]))
        .unwrap()
        .data
        .unwrap();

    assert_eq!(data.session.source, live.to_string_lossy());
    assert_eq!(data.entries[0].text, "live text");
}

#[test]
fn a_compressed_rollout_is_read() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    let text: String = codex_records("thread", "compressed text")
        .iter()
        .map(|record| record.to_string() + "\n")
        .collect();
    let path = ctx
        .roots
        .codex_sessions
        .join("2026/11/01/rollout-2026-11-01T10-00-00-thread.jsonl.zst");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(
        &path,
        ruzstd::encoding::compress_to_vec(
            text.as_bytes(),
            ruzstd::encoding::CompressionLevel::Fastest,
        ),
    )
    .unwrap();

    let data = tail(&ctx, &key(Agent::Codex, "thread"), &options(1, &[]))
        .unwrap()
        .data
        .unwrap();

    assert_eq!(data.entries[0].text, "compressed text");
}

#[test]
fn database_agents_are_read_from_private_snapshots() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    support::devin_session(&support::devin_store(&ctx), "devin-main", "devin text");
    support::opencode_session(&support::opencode_store(&ctx), "oc-main", "opencode text");

    let devin = tail(&ctx, &key(Agent::Devin, "devin-main"), &options(1, &[]))
        .unwrap()
        .data
        .unwrap();
    let opencode = tail(&ctx, &key(Agent::Opencode, "oc-main"), &options(1, &[]))
        .unwrap()
        .data
        .unwrap();

    assert_eq!(devin.entries[0].text, "devin text");
    assert_eq!(opencode.entries[0].text, "opencode text");
    assert!(ctx.scratch_dir.unwrap().is_dir());
}

#[test]
fn a_cursor_tail_reads_only_the_chat_named_after_it() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    let transcripts = ctx.roots.cursor_projects.join("slug/agent-transcripts");
    let transcript = transcripts.join("chat/chat.jsonl");
    fs::create_dir_all(transcript.parent().unwrap()).unwrap();
    fs::write(&transcript, include_str!("fixtures/jsonl/cursor.jsonl")).unwrap();
    let meta = ctx.roots.cursor_chats.join("hash/chat/meta.json");
    fs::create_dir_all(meta.parent().unwrap()).unwrap();
    fs::write(&meta, r#"{"cwd":"/fixture/project"}"#).unwrap();
    fs::write(transcripts.join("legacy.txt"), "unsupported").unwrap();
    let target = key(Agent::Cursor, "chat");

    let result = tail(&ctx, &target, &options(1, &[])).unwrap();

    assert!(!result.incomplete, "{:?}", result.diagnostics);
    assert_eq!(result.data.unwrap().session.key, target);
}

#[test]
fn a_database_tail_needs_a_scratch_directory() {
    let dir = tempfile::tempdir().unwrap();
    let mut ctx = support::context(dir.path());
    support::devin_session(&support::devin_store(&ctx), "devin-main", "devin text");
    ctx.scratch_dir = None;

    let error = tail(&ctx, &key(Agent::Devin, "devin-main"), &options(1, &[])).unwrap_err();

    assert_eq!(
        error.to_string(),
        "invalid argument: a scratch directory is needed to read sessions stored in a database"
    );
}

#[test]
fn a_missing_session_in_a_complete_store_is_not_found() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    claude_session(&ctx, "main", 1);

    let error = tail(&ctx, &key(Agent::Claude, "absent"), &options(1, &[])).unwrap_err();

    assert_eq!(error.to_string(), "invalid argument: session not found");
}

fn cli(home: &Path, args: &[&str]) -> std::process::Output {
    fs::create_dir_all(home.join("tmp")).unwrap();
    Command::new(env!("CARGO_BIN_EXE_slimetrail"))
        .env_clear()
        .env("HOME", home)
        .env("CODEX_HOME", home.join("codex"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("TMPDIR", home.join("tmp"))
        .env("TZ", "UTC")
        .arg("--index-dir")
        .arg(home.join("index"))
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn cli_tail_writes_the_entries_shape_and_creates_no_index() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    claude_session(&ctx, "main", 2);

    let output = cli(
        dir.path(),
        &[
            "tail",
            "claude:main",
            "-n",
            "2",
            "--kind",
            "message",
            "--format",
            "json",
        ],
    );

    assert_eq!(output.status.code(), Some(0));
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["version"], 1);
    assert_eq!(value["incomplete"], false);
    assert_eq!(value["data"]["session"]["ref"], "claude:main");
    let entries = value["data"]["entries"].as_array().unwrap();
    let positions: Vec<_> = entries
        .iter()
        .map(|e| e["index"].as_u64().unwrap())
        .collect();
    assert_eq!(positions, [3, 4]);
    assert!(!dir.path().join("index").exists());
    assert!(!dir.path().join("data/slimetrail").exists());
    assert_eq!(fs::read_dir(dir.path().join("tmp")).unwrap().count(), 0);
}

#[test]
fn cli_tail_prints_entry_text() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    claude_session(&ctx, "main", 1);

    let output = cli(dir.path(), &["tail", "claude:main", "-n", "1"]);

    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "Bash\n{\"command\": \"echo 0\"}\n"
    );
}

#[test]
fn cli_tail_reports_a_missing_session_as_not_found() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    claude_session(&ctx, "main", 1);

    let output = cli(dir.path(), &["tail", "claude:absent", "--format", "json"]);

    assert_eq!(output.status.code(), Some(2));
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["diagnostics"][0]["code"], "fatal");
    assert_eq!(
        value["diagnostics"][0]["message"],
        "invalid argument: session not found"
    );
}

#[test]
fn cli_tail_distinguishes_missing_default_store_from_unreadable_store() {
    let dir = tempfile::tempdir().unwrap();

    let missing = cli(dir.path(), &["tail", "pi:absent", "--format", "json"]);
    assert_eq!(missing.status.code(), Some(2));
    let missing_value: Value = serde_json::from_slice(&missing.stdout).unwrap();
    assert_eq!(missing_value["diagnostics"][0]["code"], "fatal");
    assert_eq!(
        missing_value["diagnostics"][0]["message"],
        "invalid argument: session not found"
    );

    let pi_agent = dir.path().join(".pi/agent");
    fs::create_dir_all(&pi_agent).unwrap();
    fs::write(pi_agent.join("sessions"), "not a directory").unwrap();

    let output = cli(dir.path(), &["tail", "pi:absent", "--format", "json"]);
    assert_eq!(output.status.code(), Some(1));
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["data"]["entries"], json!([]));
    assert_eq!(value["data"]["session"], Value::Null);
    assert_eq!(value["diagnostics"][0]["code"], "source_unavailable");
}

#[test]
fn cli_tail_rejects_zero_entries() {
    let dir = tempfile::tempdir().unwrap();

    let output = cli(dir.path(), &["tail", "claude:main", "-n", "0"]);

    assert_eq!(output.status.code(), Some(2));
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("must be a positive integer")
    );
}

#[test]
fn cli_tail_sweeps_snapshots_left_by_a_killed_tail() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    support::devin_session(&support::devin_store(&ctx), "devin-main", "devin text");
    let temp = dir.path().join("tmp");
    let run = || {
        cli(
            dir.path(),
            &["tail", "devin:devin-main", "--format", "json"],
        )
    };
    assert_eq!(run().status.code(), Some(0));
    let roots: Vec<_> = fs::read_dir(&temp)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(roots.len(), 1);
    let leftover = roots[0].join("proc-1-killed");
    fs::create_dir(&leftover).unwrap();
    fs::set_permissions(&leftover, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(leftover.join("owner.lock"), "").unwrap();
    fs::set_permissions(
        leftover.join("owner.lock"),
        fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    fs::create_dir(leftover.join("slimetrail-snapshot-old")).unwrap();
    fs::write(leftover.join("slimetrail-snapshot-old/snapshot.db"), "copy").unwrap();

    let output = run();

    assert_eq!(output.status.code(), Some(0));
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["data"]["entries"][0]["text"], "devin text");
    let remaining: Vec<_> = fs::read_dir(&roots[0]).unwrap().collect();
    assert_eq!(remaining.len(), 0);
}
