#[allow(dead_code)]
mod support;

use rusqlite::Connection;
use serde_json::{Value, json};
use slimetrail::{
    Agent, CodexStore, RefreshOptions, Stores,
    index::{DATABASE, IndexSession},
    refresh,
};
use std::{
    collections::BTreeSet,
    fmt::Write as _,
    fs::{self, File, OpenOptions, TryLockError},
    io::Write,
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Command, Output},
    time::{Duration, Instant, SystemTime},
};

struct RestoreMode {
    path: PathBuf,
    mode: u32,
}

impl RestoreMode {
    fn lock(path: &Path) -> Self {
        let mode = fs::metadata(path).unwrap().permissions().mode() & 0o777;
        fs::set_permissions(path, fs::Permissions::from_mode(0o000)).unwrap();
        Self {
            path: path.to_path_buf(),
            mode,
        }
    }
}

impl Drop for RestoreMode {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(self.mode));
    }
}

struct TestEnv {
    dir: tempfile::TempDir,
    home_a: PathBuf,
    home_b: PathBuf,
    index: PathBuf,
    tmp: PathBuf,
}

impl TestEnv {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let home_a = dir.path().join("home-a");
        let home_b = dir.path().join("home-b");
        let index = dir.path().join("index");
        let tmp = dir.path().join("tmp");
        fs::create_dir_all(&home_a).unwrap();
        fs::create_dir_all(&home_b).unwrap();
        fs::create_dir_all(&tmp).unwrap();
        Self {
            dir,
            home_a,
            home_b,
            index,
            tmp,
        }
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn cli(&self, home: &Path, config: Option<&Path>) -> Command {
        cli(home, config, &self.index, &self.tmp)
    }

    fn cli_in(&self, home: &Path, config: Option<&Path>, index: &Path) -> Command {
        cli(home, config, index, &self.tmp)
    }
}

fn write_claude_session(config_dir: &Path, id: &str, text: &str, timestamp: &str) -> PathBuf {
    write_claude_entries(config_dir, id, &[text, "ack"], timestamp)
}

fn write_claude_entries(
    config_dir: &Path,
    id: &str,
    messages: &[&str],
    timestamp: &str,
) -> PathBuf {
    let dir = config_dir.join("projects/app");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{id}.jsonl"));
    let mut body = String::new();
    for (idx, text) in messages.iter().enumerate() {
        let kind = if idx % 2 == 0 { "user" } else { "assistant" };
        body.push_str(
            &json!({
                "type": kind,
                "sessionId": id,
                "uuid": format!("{id}-m{idx}"),
                "cwd": "/fixture/project",
                "timestamp": timestamp,
                "message": {"content": text}
            })
            .to_string(),
        );
        body.push('\n');
    }
    fs::write(&path, body).unwrap();
    path
}

fn write_codex_session(
    codex_home: &Path,
    id: &str,
    text: &str,
    timestamp: &str,
    archived: bool,
) -> PathBuf {
    write_codex_entries(codex_home, id, &[text], timestamp, archived)
}

fn write_codex_entries(
    codex_home: &Path,
    id: &str,
    messages: &[&str],
    timestamp: &str,
    archived: bool,
) -> PathBuf {
    let sub = if archived {
        "archived_sessions"
    } else {
        "sessions"
    };
    let dir = codex_home.join(sub);
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("rollout-{id}.jsonl"));
    let mut body = format!(
        "{}\n",
        json!({"type": "session_meta", "payload": {"id": id, "cwd": "/fixture/project"}})
    );
    for text in messages {
        body.push_str(
            &json!({"type": "response_item", "timestamp": timestamp, "payload": {"type": "message", "role": "user", "content": text}})
                .to_string(),
        );
        body.push('\n');
    }
    fs::write(&path, body).unwrap();
    path
}

fn write_pi_session(pi_dir: &Path, id: &str, text: &str, timestamp: &str) -> PathBuf {
    let dir = pi_dir.join("sessions/app");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("2026-08-10_{id}.jsonl"));
    fs::write(
        &path,
        format!(
            "{}\n{}\n",
            json!({"type": "session", "id": id, "cwd": "/fixture/project", "timestamp": timestamp}),
            json!({"type": "message", "id": format!("{id}-m1"), "timestamp": timestamp, "message": {"role": "user", "content": text}})
        ),
    )
    .unwrap();
    path
}

fn write_antigravity_session(agy_dir: &Path, id: &str, text: &str) {
    let db = support::antigravity_summary_at(agy_dir);
    support::antigravity_legacy_at(agy_dir, &db, id, text);
}

fn write_droid_session(factory_dir: &Path, id: &str, text: &str) -> PathBuf {
    let dir = factory_dir.join("sessions/app");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{id}.jsonl"));
    fs::write(
        &path,
        format!(
            "{}\n{}\n",
            json!({"type": "session_start", "id": id, "cwd": "/fixture/project", "title": "Droid title"}),
            json!({"type": "message", "id": format!("{id}-m1"), "timestamp": "2026-08-10T10:05:00Z", "message": {"role": "user", "content": text}})
        ),
    )
    .unwrap();
    path
}

fn write_cursor_session(cursor_dir: &Path, id: &str, text: &str) -> PathBuf {
    let dir = cursor_dir.join("projects/app/agent-transcripts");
    let chat = cursor_dir.join("chats/hash").join(id);
    fs::create_dir_all(&dir).unwrap();
    fs::create_dir_all(&chat).unwrap();
    fs::write(
        chat.join("meta.json"),
        json!({
            "cwd": "/fixture/project",
            "title": "Cursor title",
            "createdAtMs": 1_786_356_360_000_i64,
            "updatedAtMs": 1_786_356_480_000_i64
        })
        .to_string(),
    )
    .unwrap();
    let path = dir.join(format!("{id}.jsonl"));
    fs::write(
        &path,
        json!({"role": "user", "message": {"content": [{"type": "text", "text": text}]}})
            .to_string()
            + "\n",
    )
    .unwrap();
    path
}

fn write_devin_session(devin_dir: &Path, id: &str, text: &str) {
    let path = devin_dir.join("cli/sessions.db");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let db = Connection::open(path).unwrap();
    db.execute_batch(include_str!("fixtures/devin-schema.sql"))
        .unwrap();
    support::devin_session(&db, id, text);
}

fn write_opencode_session(opencode_dir: &Path, id: &str, text: &str) {
    let path = opencode_dir.join("opencode.db");
    fs::create_dir_all(opencode_dir).unwrap();
    let db = Connection::open(path).unwrap();
    db.execute_batch(include_str!("fixtures/opencode-schema.sql"))
        .unwrap();
    support::opencode_session(&db, id, text);
}

fn cli(home: &Path, config: Option<&Path>, index: &Path, tmp: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_slimetrail"));
    command
        .env_clear()
        .env("HOME", home)
        .env("TMPDIR", tmp)
        .env("TZ", "UTC")
        .arg("--index-dir")
        .arg(index);
    if let Some(config) = config {
        command.env("SLIMETRAIL_CONFIG", config);
    }
    command
}

fn run_json(mut command: Command, args: &[&str], expected_code: i32) -> Value {
    let output = command
        .args(["--format", "json"])
        .args(args)
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(expected_code),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["version"], 1);
    value
}

fn raw_index_contains(root: &Path, needle: &[u8]) -> bool {
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let entry = entry.unwrap();
            let ty = entry.file_type().unwrap();
            if ty.is_dir() {
                pending.push(entry.path());
            } else if ty.is_file()
                && fs::read(entry.path())
                    .unwrap()
                    .windows(needle.len())
                    .any(|w| w == needle)
            {
                return true;
            }
        }
    }
    false
}

fn wait_for_search_worker(index_dir: &Path) {
    let start = Instant::now();
    while !index_dir.join("search-refresh.lock").exists() {
        assert!(start.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(10));
    }
    let lease = File::open(index_dir.join("search-refresh.lock")).unwrap();
    while matches!(lease.try_lock(), Err(TryLockError::WouldBlock)) {
        assert!(start.elapsed() < Duration::from_secs(20));
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn populate_all_agents(home: &Path, suffix: &str) {
    let needle = format!("shared-needle from {suffix}");
    write_claude_session(
        &home.join(".claude"),
        &format!("claude-{suffix}"),
        &needle,
        "2026-08-10T10:00:00Z",
    );
    write_codex_session(
        &home.join(".codex"),
        &format!("codex-{suffix}"),
        &needle,
        "2026-08-10T10:01:00Z",
        false,
    );
    write_pi_session(
        &home.join(".pi/agent"),
        &format!("pi-{suffix}"),
        &needle,
        "2026-08-10T10:02:00Z",
    );
    write_antigravity_session(
        &home.join(".gemini/antigravity-cli"),
        &format!("agy-{suffix}"),
        &needle,
    );
    write_cursor_session(&home.join(".cursor"), &format!("cursor-{suffix}"), &needle);
    write_devin_session(
        &home.join(".local/share/devin"),
        &format!("devin-{suffix}"),
        &needle,
    );
    write_droid_session(&home.join(".factory"), &format!("droid-{suffix}"), &needle);
    write_opencode_session(
        &home.join(".local/share/opencode"),
        &format!("opencode-{suffix}"),
        &needle,
    );
}

fn write_all_stores_config(config: &Path, home_a: &Path, home_b: &Path) {
    fs::write(
        config,
        format!(
            concat!(
                "[stores]\n",
                "antigravity = [{agy_a:?}, {agy_b:?}]\n",
                "claude = [{claude_a:?}, {claude_b:?}]\n",
                "codex = [{codex_a:?}, {codex_b:?}]\n",
                "cursor = [{cursor_a:?}, {cursor_b:?}]\n",
                "devin = [{devin_a:?}, {devin_b:?}]\n",
                "droid = [{droid_a:?}, {droid_b:?}]\n",
                "opencode = [{oc_a:?}, {oc_b:?}]\n",
                "pi = [{pi_a:?}, {pi_b:?}]\n",
            ),
            agy_a = home_a.join(".gemini/antigravity-cli"),
            agy_b = home_b.join(".gemini/antigravity-cli"),
            claude_a = home_a.join(".claude"),
            claude_b = home_b.join(".claude"),
            codex_a = home_a.join(".codex"),
            codex_b = home_b.join(".codex"),
            cursor_a = home_a.join(".cursor"),
            cursor_b = home_b.join(".cursor"),
            devin_a = home_a.join(".local/share/devin"),
            devin_b = home_b.join(".local/share/devin"),
            droid_a = home_a.join(".factory"),
            droid_b = home_b.join(".factory"),
            oc_a = home_a.join(".local/share/opencode"),
            oc_b = home_b.join(".local/share/opencode"),
            pi_a = home_a.join(".pi/agent"),
            pi_b = home_b.join(".pi/agent"),
        ),
    )
    .unwrap();
}

fn has_diagnostic(value: &Value, code: &str) -> bool {
    value["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .any(|d| d["code"] == code)
}

fn ref_set(value: &Value, field: &str) -> BTreeSet<String> {
    value["data"][field]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["ref"].as_str().unwrap().to_owned())
        .collect()
}

fn all_expected_refs() -> BTreeSet<String> {
    [
        "antigravity:agy-a",
        "antigravity:agy-b",
        "claude:claude-a",
        "claude:claude-b",
        "codex:codex-a",
        "codex:codex-b",
        "cursor:cursor-a",
        "cursor:cursor-b",
        "devin:devin-a",
        "devin:devin-b",
        "droid:droid-a",
        "droid:droid-b",
        "opencode:opencode-a",
        "opencode:opencode-b",
        "pi:pi-a",
        "pi:pi-b",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect()
}

#[test]
fn all_commands_cover_multiple_folders_across_every_agent() {
    let env = TestEnv::new();
    populate_all_agents(&env.home_a, "a");
    populate_all_agents(&env.home_b, "b");
    let config = env.path().join("config.toml");
    write_all_stores_config(&config, &env.home_a, &env.home_b);
    let expected = all_expected_refs();

    let indexed = run_json(env.cli(&env.home_a, Some(&config)), &["index"], 0);
    assert_eq!(indexed["incomplete"], false);
    assert_eq!(indexed["data"]["discovered"], 16);

    let searched = run_json(
        env.cli(&env.home_a, Some(&config)),
        &["search", "shared-needle", "--scope", "all"],
        0,
    );
    let search_refs: BTreeSet<String> = searched["data"]["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|hit| hit["ref"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(search_refs, expected);

    let listed = run_json(
        env.cli(&env.home_a, Some(&config)),
        &["sessions", "--scope", "all"],
        0,
    );
    let list_refs: BTreeSet<String> = listed["data"]["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["ref"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(list_refs, expected);

    let timed = run_json(
        env.cli(&env.home_a, Some(&config)),
        &[
            "timeline",
            "--scope",
            "all",
            "--since",
            "2026-08-09",
            "--until",
            "2026-08-11",
        ],
        0,
    );
    assert_eq!(ref_set(&timed, "sessions"), expected);

    for session_ref in [
        "claude:claude-b",
        "codex:codex-b",
        "cursor:cursor-b",
        "devin:devin-b",
        "pi:pi-b",
        "antigravity:agy-b",
        "opencode:opencode-b",
        "droid:droid-b",
    ] {
        let read = run_json(
            env.cli(&env.home_a, Some(&config)),
            &["read", session_ref],
            0,
        );
        assert_eq!(read["data"]["ref"], session_ref);
        assert!(read["data"]["body"].as_str().unwrap().contains("from b"));

        let entries = run_json(
            env.cli(&env.home_a, Some(&config)),
            &["entries", session_ref],
            0,
        );
        assert_eq!(entries["data"]["session"]["ref"], session_ref);
        assert!(
            entries["data"]["entries"]
                .to_string()
                .contains("shared-needle from b"),
            "{session_ref}: {entries}"
        );

        let tailed = run_json(
            env.cli(&env.home_a, Some(&config)),
            &["tail", session_ref],
            0,
        );
        assert_eq!(tailed["data"]["session"]["ref"], session_ref);
        assert!(
            tailed["data"]["entries"]
                .to_string()
                .contains("shared-needle from b"),
            "{session_ref}: {tailed}"
        );
    }
}

#[test]
fn two_callers_with_different_home_and_env_share_the_same_index_namespace() {
    let env = TestEnv::new();
    let alt_home = env.path().join("home-alt");
    fs::create_dir_all(&alt_home).unwrap();
    populate_all_agents(&env.home_a, "a");
    populate_all_agents(&env.home_b, "b");
    let config = env.path().join("config.toml");
    write_all_stores_config(&config, &env.home_a, &env.home_b);

    let first = run_json(env.cli(&env.home_a, Some(&config)), &["index"], 0);
    assert_eq!(first["incomplete"], false);
    assert_eq!(first["data"]["reparsed"], 16);

    let mut caller_b = env.cli(&env.home_b, Some(&config));
    caller_b
        .env("CLAUDE_CONFIG_DIR", env.home_b.join(".claude"))
        .env("CODEX_HOME", env.home_b.join(".codex"))
        .env("PI_CODING_AGENT_DIR", env.home_b.join(".pi/agent"))
        .env(
            "ANTIGRAVITY_DATA_DIR",
            env.home_b.join(".gemini/antigravity-cli"),
        )
        .env("XDG_CONFIG_HOME", alt_home.join(".config"))
        .env("XDG_DATA_HOME", env.home_b.join(".local/share"));
    let second = run_json(caller_b, &["index"], 0);
    assert_eq!(second["incomplete"], false);
    assert_eq!(second["data"]["reused"], 16);
    assert_eq!(second["data"]["reparsed"], 0);

    let third = run_json(env.cli(&alt_home, Some(&config)), &["index"], 0);
    assert_eq!(third["incomplete"], false);
    assert_eq!(third["data"]["reused"], 16);
    assert_eq!(third["data"]["reparsed"], 0);

    let db = Connection::open(env.index.join(DATABASE)).unwrap();
    let ns_per_agent: Vec<(String, i64)> = db
        .prepare(
            "SELECT agent, count(DISTINCT namespace) FROM sources GROUP BY agent ORDER BY agent",
        )
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(ns_per_agent.len(), 8);
    for (agent, count) in ns_per_agent {
        assert_eq!(count, 1, "agent {agent} split across {count} namespaces");
    }
}

#[test]
fn absent_home_defaults_do_not_split_index_or_fail() {
    let env = TestEnv::new();
    let populated_home = &env.home_a;
    let empty_home = &env.home_b;

    write_droid_session(&populated_home.join(".factory"), "d-1", "present droid");
    write_devin_session(
        &populated_home.join(".local/share/devin"),
        "v-1",
        "present devin",
    );
    write_opencode_session(
        &populated_home.join(".local/share/opencode"),
        "o-1",
        "present opencode",
    );

    let config = env.path().join("config.toml");
    fs::write(
        &config,
        format!(
            concat!(
                "[stores]\n",
                "droid = [{droid:?}]\n",
                "devin = [{devin:?}]\n",
                "opencode = [{oc:?}]\n",
            ),
            droid = populated_home.join(".factory"),
            devin = populated_home.join(".local/share/devin"),
            oc = populated_home.join(".local/share/opencode"),
        ),
    )
    .unwrap();

    let agents = "--agent=droid,devin,opencode";
    let first = run_json(
        env.cli(populated_home, Some(&config)),
        &["index", agents],
        0,
    );
    assert_eq!(first["incomplete"], false);
    assert_eq!(first["data"]["reparsed"], 3);

    let second = run_json(env.cli(empty_home, Some(&config)), &["index", agents], 0);
    assert_eq!(second["incomplete"], false, "{second}");
    assert_eq!(second["data"]["reused"], 3);
    assert_eq!(second["data"]["reparsed"], 0);

    let db = Connection::open(env.index.join(DATABASE)).unwrap();
    for agent in ["droid", "devin", "opencode"] {
        let count: i64 = db
            .query_row(
                "SELECT count(DISTINCT namespace) FROM sources WHERE agent=?1",
                [agent],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1, "{agent}");
    }
}

#[test]
fn missing_config_folder_is_reported_as_incomplete() {
    let env = TestEnv::new();
    write_droid_session(&env.home_a.join(".factory"), "d-1", "present droid");

    let missing_config = env.path().join("missing-config.toml");
    let missing_droid = env.path().join("does-not-exist-droid");
    let missing_archive = env.path().join("does-not-exist-archive");
    fs::write(
        &missing_config,
        format!(
            "[stores]\ndroid = [{present:?}, {missing_droid:?}]\narchive = [{missing_archive:?}]\n",
            present = env.home_a.join(".factory"),
        ),
    )
    .unwrap();
    let incomplete = run_json(
        env.cli(&env.home_b, Some(&missing_config)),
        &["index", "--agent=droid"],
        1,
    );
    assert_eq!(incomplete["incomplete"], true);
    assert_eq!(incomplete["data"]["discovered"], 1);
    let diags = incomplete["diagnostics"].as_array().unwrap();
    for expected in ["does-not-exist-droid", "does-not-exist-archive"] {
        assert!(
            diags.iter().any(|d| {
                d["code"] == "source_unavailable"
                    && d["source"].as_str().is_some_and(|s| s.contains(expected))
            }),
            "missing diagnostic for {expected}: {diags:?}"
        );
    }
}

#[test]
fn without_stores_existing_index_is_not_rebuilt() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = support::context(dir.path());
    write_claude_session(
        ctx.roots.claude_projects.parent().unwrap(),
        "keep-1",
        "legacy text",
        "2026-08-10T10:00:00Z",
    );
    write_codex_session(
        ctx.roots.codex_sessions.parent().unwrap(),
        "codex-keep",
        "legacy codex",
        "2026-08-10T10:00:00Z",
        false,
    );
    let legacy_ns = IndexSession::open(&ctx).unwrap().namespace().to_owned();
    let first = refresh(
        &ctx,
        &BTreeSet::from([Agent::Claude, Agent::Codex]),
        &RefreshOptions::FULL,
    )
    .unwrap();
    assert_eq!(first.data.unwrap().reparsed, 2);

    let second = refresh(
        &ctx,
        &BTreeSet::from([Agent::Claude, Agent::Codex]),
        &RefreshOptions::FULL,
    )
    .unwrap();
    let stats = second.data.unwrap();
    assert_eq!(stats.reused, 2);
    assert_eq!(stats.reparsed, 0);
    assert_eq!(IndexSession::open(&ctx).unwrap().namespace(), legacy_ns);

    let extra_claude = dir.path().join("extra-claude");
    write_claude_session(
        &extra_claude,
        "keep-2",
        "extra text",
        "2026-08-10T10:01:00Z",
    );
    let with_extra = ctx.with_stores(Stores {
        claude: vec![extra_claude],
        ..Stores::default()
    });
    let session = IndexSession::open(&with_extra).unwrap();
    assert_eq!(session.namespace_for(Agent::Codex), legacy_ns);
    assert_ne!(session.namespace_for(Agent::Claude), legacy_ns);
    drop(session);

    let third = refresh(
        &with_extra,
        &BTreeSet::from([Agent::Codex]),
        &RefreshOptions::FULL,
    )
    .unwrap();
    let codex_stats = third.data.unwrap();
    assert_eq!(codex_stats.reused, 1);
    assert_eq!(codex_stats.reparsed, 0);
}

#[test]
fn duplicate_folders_are_read_once_and_duplicate_session_ids_are_reported() {
    let env = TestEnv::new();
    write_claude_session(
        &env.home_a.join(".claude"),
        "dup-check",
        "only one copy",
        "2026-08-10T10:00:00Z",
    );
    let config_dedup = env.path().join("dedup.toml");
    fs::write(
        &config_dedup,
        format!(
            "[stores]\nclaude = [{a:?}, {a:?}, {alias:?}]\n",
            a = env.home_a.join(".claude"),
            alias = env.home_a.join(".claude/./projects/.."),
        ),
    )
    .unwrap();
    let dedup = run_json(
        env.cli(&env.home_a, Some(&config_dedup)),
        &["index", "--agent=claude"],
        0,
    );
    assert_eq!(dedup["incomplete"], false);
    assert_eq!(dedup["data"]["discovered"], 1);

    write_claude_session(
        &env.home_b.join(".claude"),
        "dup-check",
        "second copy text",
        "2026-08-10T10:05:00Z",
    );
    let config_conflict = env.path().join("conflict.toml");
    fs::write(
        &config_conflict,
        format!(
            "[stores]\nclaude = [{a:?}, {b:?}]\n",
            a = env.home_a.join(".claude"),
            b = env.home_b.join(".claude"),
        ),
    )
    .unwrap();
    for args in [
        &["index", "--agent=claude"][..],
        &["search", "copy", "--agent=claude", "--scope", "all"][..],
        &["sessions", "--agent=claude", "--scope", "all"][..],
        &["read", "claude:dup-check"][..],
        &["tail", "claude:dup-check"][..],
    ] {
        let value = run_json(env.cli(&env.home_a, Some(&config_conflict)), args, 1);
        assert_eq!(value["incomplete"], true, "{args:?}: {value}");
        assert!(
            value["diagnostics"]
                .as_array()
                .unwrap()
                .iter()
                .any(|d| d["code"] == "duplicate_identity"),
            "{args:?}: {value}"
        );
    }
}

#[test]
fn cross_store_live_session_wins_over_archive_in_another_inner_source() {
    let env = TestEnv::new();
    write_claude_session(
        &env.home_a.join(".claude"),
        "store-a-only",
        "store a text",
        "2026-08-10T10:00:00Z",
    );
    write_claude_session(
        &env.home_b.join(".claude"),
        "live-wins",
        "LIVE_CLAUDE_CONTENT",
        "2026-08-10T10:06:00Z",
    );
    let archive = env.path().join("archive");
    let archived_staging = env.path().join("arch-staging");
    let archived_src = write_claude_session(
        &archived_staging,
        "live-wins",
        "ARCHIVED_CLAUDE_CONTENT",
        "2026-08-10T10:01:00Z",
    );
    fs::create_dir_all(archive.join("label")).unwrap();
    fs::copy(&archived_src, archive.join("label/live-wins.jsonl")).unwrap();

    fs::create_dir_all(env.home_a.join(".codex/sessions")).unwrap();
    write_codex_session(
        &env.home_a.join(".codex"),
        "codex-live-wins",
        "ARCHIVED_CODEX_CONTENT",
        "2026-08-10T10:01:00Z",
        true,
    );
    write_codex_session(
        &env.home_b.join(".codex"),
        "codex-live-wins",
        "LIVE_CODEX_CONTENT",
        "2026-08-10T10:06:00Z",
        false,
    );

    let config = env.path().join("live-wins.toml");
    fs::write(
        &config,
        format!(
            "[stores]\nclaude = [{ca:?}, {cb:?}]\ncodex = [{xa:?}, {xb:?}]\narchive = [{archive:?}]\n",
            ca = env.home_a.join(".claude"),
            cb = env.home_b.join(".claude"),
            xa = env.home_a.join(".codex"),
            xb = env.home_b.join(".codex"),
        ),
    )
    .unwrap();

    let listed = run_json(
        env.cli(&env.home_a, Some(&config)),
        &["sessions", "--agent=claude,codex", "--scope", "all"],
        0,
    );
    assert_eq!(listed["incomplete"], false, "{listed}");
    for (reference, expected_text) in [
        ("claude:live-wins", "LIVE_CLAUDE_CONTENT"),
        ("codex:codex-live-wins", "LIVE_CODEX_CONTENT"),
    ] {
        let matching: Vec<_> = listed["data"]["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|s| s["ref"] == reference)
            .collect();
        assert_eq!(matching.len(), 1, "{reference}");
        assert_eq!(matching[0]["archived"], false, "{reference}");
        let read = run_json(env.cli(&env.home_a, Some(&config)), &["read", reference], 0);
        assert!(
            read["data"]["body"]
                .as_str()
                .unwrap()
                .contains(expected_text),
            "{read}"
        );
    }
}

#[test]
fn unreadable_named_folder_is_reported_and_harness_home_is_never_walked() {
    let env = TestEnv::new();
    for home in [&env.home_a, &env.home_b] {
        let suffix = if home == &env.home_a { "a" } else { "b" };
        write_claude_session(
            &home.join(".claude"),
            &format!("c-{suffix}"),
            "readable needle",
            "2026-08-10T10:00:00Z",
        );
        write_codex_session(
            &home.join(".codex"),
            &format!("x-{suffix}"),
            "readable needle",
            "2026-08-10T10:00:00Z",
            false,
        );
        write_pi_session(
            &home.join(".pi/agent"),
            &format!("p-{suffix}"),
            "readable needle",
            "2026-08-10T10:00:00Z",
        );
    }

    let extra_claude = env.home_b.join(".claude");
    let extra_codex = env.home_b.join(".codex");
    let extra_pi = env.home_b.join(".pi/agent");
    let mut guards = Vec::new();
    for harness_home in [&extra_claude, &extra_codex, &extra_pi] {
        fs::write(
            harness_home.join("decoy-outside-sessions.jsonl"),
            r#"{"type":"user","sessionId":"decoy","message":"DECOY_OUTSIDE_TEXT"}"#,
        )
        .unwrap();
        let private_dir = harness_home.join("private-non-session-dir");
        fs::create_dir_all(&private_dir).unwrap();
        fs::write(private_dir.join("secret.jsonl"), "never read").unwrap();
        guards.push(RestoreMode::lock(&private_dir));
    }

    let config = env.path().join("config.toml");
    fs::write(
        &config,
        format!("[stores]\nclaude = [{extra_claude:?}]\ncodex = [{extra_codex:?}]\npi = [{extra_pi:?}]\n"),
    )
    .unwrap();
    let ok = run_json(
        env.cli(&env.home_a, Some(&config)),
        &[
            "search",
            "readable needle",
            "--agent=claude,codex,pi",
            "--scope",
            "all",
        ],
        0,
    );
    assert_eq!(ok["incomplete"], false, "{ok}");
    assert_eq!(ok["data"]["count"], 6);
    let decoy = run_json(
        env.cli(&env.home_a, Some(&config)),
        &[
            "search",
            "DECOY_OUTSIDE_TEXT",
            "--agent=claude,codex,pi",
            "--scope",
            "all",
        ],
        0,
    );
    assert_eq!(decoy["data"]["count"], 0);
    drop(guards);

    let _locked = RestoreMode::lock(&extra_claude.join("projects"));
    let unreadable = run_json(
        env.cli_in(
            &env.home_a,
            Some(&config),
            &env.path().join("idx-unreadable"),
        ),
        &[
            "search",
            "readable needle",
            "--agent=claude",
            "--scope",
            "all",
        ],
        1,
    );
    assert_eq!(unreadable["incomplete"], true);
    assert_eq!(unreadable["data"]["count"], 1);
    assert!(
        unreadable["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["code"] == "source_unavailable"),
        "{unreadable}"
    );
}

fn write_locked_held_claude_with_subagent(config_dir: &Path) -> [RestoreMode; 3] {
    let held_file = write_claude_session(
        config_dir,
        "held-parent",
        "HELD_PARENT_SECRET_888",
        "2026-08-10T10:03:00Z",
    );
    let subagent_dir = config_dir.join("projects/app/held-parent/subagents");
    fs::create_dir_all(&subagent_dir).unwrap();
    let subagent_file = subagent_dir.join("agent-sub1.jsonl");
    fs::write(
        &subagent_file,
        json!({
            "type": "user",
            "sessionId": "held-parent",
            "agentId": "sub1",
            "cwd": "/fixture/project",
            "message": {"content": "HELD_SUBAGENT_SECRET_888"}
        })
        .to_string()
            + "\n",
    )
    .unwrap();
    let held_lock = RestoreMode::lock(&held_file);
    let subagent_lock = RestoreMode::lock(&subagent_file);
    let parent_lock = RestoreMode::lock(&config_dir.join("projects/app/held-parent"));
    [parent_lock, subagent_lock, held_lock]
}

#[test]
fn exclusions_skip_listed_claude_session_and_subagents_and_scrub_added_folder_paths() {
    let env = TestEnv::new();
    write_claude_session(
        &env.home_a.join(".claude"),
        "visible-a",
        "shared visible token",
        "2026-08-10T10:00:00Z",
    );
    write_claude_session(
        &env.home_b.join(".claude"),
        "visible-b",
        "shared visible token",
        "2026-08-10T10:01:00Z",
    );
    let later_held = write_claude_session(
        &env.home_b.join(".claude"),
        "later-held",
        "CANARY_ADDED_FOLDER_SECRET_999",
        "2026-08-10T10:02:00Z",
    );
    let _locks = write_locked_held_claude_with_subagent(&env.home_b.join(".claude"));

    let exclude_file = env.path().join("held.json");
    fs::write(
        &exclude_file,
        json!({"version": 1, "sessions": ["claude:held-parent"], "paths": []}).to_string(),
    )
    .unwrap();
    let config = env.path().join("config.toml");
    fs::write(
        &config,
        format!(
            "exclude_file = {exclude_file:?}\n[stores]\nclaude = [{a:?}, {b:?}]\n",
            a = env.home_a.join(".claude"),
            b = env.home_b.join(".claude"),
        ),
    )
    .unwrap();

    let indexed = run_json(
        env.cli(&env.home_a, Some(&config)),
        &["index", "--agent=claude"],
        0,
    );
    assert_eq!(indexed["incomplete"], false, "{indexed}");
    assert_eq!(indexed["data"]["discovered"], 3);
    assert!(has_diagnostic(&indexed, "sessions_excluded"), "{indexed}");
    assert!(!raw_index_contains(&env.index, b"HELD_PARENT_SECRET_888"));
    assert!(!raw_index_contains(&env.index, b"HELD_SUBAGENT_SECRET_888"));
    assert!(raw_index_contains(
        &env.index,
        b"CANARY_ADDED_FOLDER_SECRET_999"
    ));

    fs::write(
        &exclude_file,
        json!({"version": 1, "sessions": ["claude:held-parent"], "paths": [later_held]})
            .to_string(),
    )
    .unwrap();
    let searched = run_json(
        env.cli(&env.home_a, Some(&config)),
        &[
            "search",
            "CANARY_ADDED_FOLDER_SECRET_999",
            "--agent=claude",
            "--scope",
            "all",
        ],
        0,
    );
    assert_eq!(searched["incomplete"], false, "{searched}");
    assert_eq!(searched["data"]["count"], 0);
    assert!(!raw_index_contains(
        &env.index,
        b"CANARY_ADDED_FOLDER_SECRET_999"
    ));

    let visible = run_json(
        env.cli(&env.home_a, Some(&config)),
        &[
            "search",
            "shared visible token",
            "--agent=claude",
            "--scope",
            "all",
        ],
        0,
    );
    assert_eq!(
        ref_set(&visible, "results"),
        BTreeSet::from(["claude:visible-a".into(), "claude:visible-b".into()])
    );

    let tail_held = env
        .cli(&env.home_a, Some(&config))
        .args(["tail", "claude:later-held"])
        .output()
        .unwrap();
    assert_eq!(tail_held.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&tail_held.stderr);
    assert!(
        stderr.contains("exclusion list") || stderr.contains("not found"),
        "{stderr}"
    );
}

#[test]
fn missing_exclusion_list_refuses_every_reading_entry_point() {
    let env = TestEnv::new();
    write_claude_session(
        &env.home_a.join(".claude"),
        "visible-a",
        "shared visible token",
        "2026-08-10T10:00:00Z",
    );
    write_claude_session(
        &env.home_b.join(".claude"),
        "visible-b",
        "shared visible token",
        "2026-08-10T10:01:00Z",
    );

    let missing_list = env.path().join("missing-held.json");
    let bad_config = env.path().join("bad-exclude.toml");
    fs::write(
        &bad_config,
        format!(
            "exclude_file = {missing_list:?}\n[stores]\nclaude = [{a:?}, {b:?}]\n",
            a = env.home_a.join(".claude"),
            b = env.home_b.join(".claude"),
        ),
    )
    .unwrap();
    let untouched_index = env.path().join("untouched-index");
    for args in [
        &["search", "shared", "--agent=claude", "--scope", "all"][..],
        &["sessions", "--agent=claude", "--scope", "all"][..],
        &["timeline", "--agent=claude", "--scope", "all"][..],
        &["read", "claude:visible-a"][..],
        &["entries", "claude:visible-a"][..],
        &["tail", "claude:visible-a"][..],
        &["index", "--agent=claude"][..],
    ] {
        let output: Output = env
            .cli_in(&env.home_a, Some(&bad_config), &untouched_index)
            .args(args)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{args:?}: {output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("invalid exclude file"),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            !untouched_index.exists(),
            "{args:?} created index despite missing exclusion list"
        );
    }
}

#[test]
fn forget_removes_listed_path_in_added_folder_and_index_dir_overlap_is_rejected() {
    let env = TestEnv::new();
    write_claude_session(
        &env.home_a.join(".claude"),
        "keep-a",
        "KEEP_FORGET_TOKEN",
        "2026-08-10T10:00:00Z",
    );
    let forget_path = write_claude_session(
        &env.home_b.join(".claude"),
        "forget-b",
        "FORGET_ADDED_CANARY_555",
        "2026-08-10T10:01:00Z",
    );
    fs::create_dir_all(env.home_b.join(".codex/sessions")).unwrap();
    let config = env.path().join("config.toml");
    fs::write(
        &config,
        format!(
            "[stores]\nclaude = [{a:?}, {b:?}]\ncodex = [{{ path = {codex_b:?}, title_index = false }}]\n",
            a = env.home_a.join(".claude"),
            b = env.home_b.join(".claude"),
            codex_b = env.home_b.join(".codex"),
        ),
    )
    .unwrap();
    run_json(
        env.cli(&env.home_a, Some(&config)),
        &["index", "--agent=claude"],
        0,
    );
    assert!(raw_index_contains(&env.index, b"FORGET_ADDED_CANARY_555"));

    let exclude_file = env.path().join("forget.json");
    fs::write(
        &exclude_file,
        json!({"version": 1, "sessions": [], "paths": [forget_path]}).to_string(),
    )
    .unwrap();
    let forgotten = run_json(
        env.cli(&env.home_a, Some(&config)),
        &["forget", "--exclude-file", exclude_file.to_str().unwrap()],
        0,
    );
    assert_eq!(forgotten["data"]["removed"], 1);
    assert!(!raw_index_contains(&env.index, b"FORGET_ADDED_CANARY_555"));
    assert!(raw_index_contains(&env.index, b"KEEP_FORGET_TOKEN"));

    for overlap in [
        env.home_b.join(".claude/projects/overlap-idx"),
        env.home_b.join(".codex/overlap-idx"),
    ] {
        let rejected = env
            .cli_in(&env.home_a, Some(&config), &overlap)
            .args(["index", "--agent=claude"])
            .output()
            .unwrap();
        assert_eq!(rejected.status.code(), Some(2));
        assert!(
            String::from_utf8_lossy(&rejected.stderr).contains("overlaps a native source root"),
            "{}",
            String::from_utf8_lossy(&rejected.stderr)
        );
        assert!(!overlap.exists());
    }
}

#[test]
fn codex_title_index_false_never_opens_session_index_while_reading_sessions_and_archives() {
    let env = TestEnv::new();
    write_codex_session(
        &env.home_a.join(".codex"),
        "codex-a",
        "codex multi needle",
        "2026-08-10T10:00:00Z",
        false,
    );
    write_codex_session(
        &env.home_b.join(".codex"),
        "codex-b-live",
        "codex multi needle",
        "2026-08-10T10:01:00Z",
        false,
    );
    write_codex_session(
        &env.home_b.join(".codex"),
        "codex-b-arch",
        "codex multi needle",
        "2026-08-10T10:02:00Z",
        true,
    );

    let title_index = env.home_b.join(".codex/session_index.jsonl");
    fs::write(
        &title_index,
        concat!(
            "{\"id\":\"held-codex\",\"thread_name\":\"HELD_CODEX_TITLE_CANARY\"}\n",
            "{\"id\":\"codex-b-live\",\"thread_name\":\"LIVE_CODEX_TITLE_FROM_INDEX\"}\n",
        ),
    )
    .unwrap();
    let _locked_title_index = RestoreMode::lock(&title_index);

    let exclude_file = env.path().join("held.json");
    fs::write(
        &exclude_file,
        json!({"version": 1, "sessions": ["codex:held-codex"], "paths": []}).to_string(),
    )
    .unwrap();
    let config = env.path().join("config.toml");
    fs::write(
        &config,
        format!(
            "exclude_file = {exclude_file:?}\n[stores]\ncodex = [{a:?}, {{ path = {b:?}, title_index = false }}]\n",
            a = env.home_a.join(".codex"),
            b = env.home_b.join(".codex"),
        ),
    )
    .unwrap();

    let first = run_json(
        env.cli(&env.home_a, Some(&config)),
        &["index", "--agent=codex"],
        0,
    );
    assert_eq!(first["incomplete"], false, "{first}");
    assert_eq!(first["data"]["discovered"], 3);
    assert!(raw_index_contains(&env.index, b"codex multi needle"));
    assert!(!raw_index_contains(&env.index, b"HELD_CODEX_TITLE_CANARY"));
    assert!(!raw_index_contains(
        &env.index,
        b"LIVE_CODEX_TITLE_FROM_INDEX"
    ));

    let second = run_json(
        env.cli(&env.home_b, Some(&config)),
        &["index", "--agent=codex"],
        0,
    );
    assert_eq!(second["incomplete"], false, "{second}");
    assert_eq!(second["data"]["reused"], 3);
    assert_eq!(second["data"]["reparsed"], 0);

    let sessions = run_json(
        env.cli(&env.home_a, Some(&config)),
        &["sessions", "--agent=codex", "--scope", "all"],
        0,
    );
    let refs: BTreeSet<String> = sessions["data"]["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["ref"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        refs,
        BTreeSet::from([
            "codex:codex-a".into(),
            "codex:codex-b-arch".into(),
            "codex:codex-b-live".into(),
        ])
    );
}

#[test]
fn codex_title_index_included_never_writes_held_title_to_output_or_index() {
    let env = TestEnv::new();
    write_codex_session(
        &env.home_a.join(".codex"),
        "codex-a",
        "codex multi needle",
        "2026-08-10T10:00:00Z",
        false,
    );
    write_codex_session(
        &env.home_b.join(".codex"),
        "codex-b-live",
        "codex multi needle",
        "2026-08-10T10:01:00Z",
        false,
    );
    fs::write(
        env.home_b.join(".codex/session_index.jsonl"),
        concat!(
            "{\"id\":\"held-codex\",\"thread_name\":\"HELD_CODEX_TITLE_CANARY\"}\n",
            "{\"id\":\"codex-b-live\",\"thread_name\":\"LIVE_CODEX_TITLE_FROM_INDEX\"}\n",
        ),
    )
    .unwrap();
    let exclude_file = env.path().join("held.json");
    fs::write(
        &exclude_file,
        json!({"version": 1, "sessions": ["codex:held-codex"], "paths": []}).to_string(),
    )
    .unwrap();
    let config = env.path().join("with-titles.toml");
    fs::write(
        &config,
        format!(
            "exclude_file = {exclude_file:?}\n[stores]\ncodex = [{a:?}, {b:?}]\n",
            a = env.home_a.join(".codex"),
            b = env.home_b.join(".codex"),
        ),
    )
    .unwrap();

    let indexed = run_json(
        env.cli(&env.home_a, Some(&config)),
        &["index", "--agent=codex"],
        0,
    );
    assert_eq!(indexed["incomplete"], false, "{indexed}");
    assert!(raw_index_contains(
        &env.index,
        b"LIVE_CODEX_TITLE_FROM_INDEX"
    ));
    assert!(!raw_index_contains(&env.index, b"HELD_CODEX_TITLE_CANARY"));
    let search_held = run_json(
        env.cli(&env.home_a, Some(&config)),
        &[
            "search",
            "HELD_CODEX_TITLE_CANARY",
            "--agent=codex",
            "--scope",
            "all",
        ],
        0,
    );
    assert_eq!(search_held["data"]["count"], 0);
}

#[test]
fn index_coverage_rewrite_preserves_stores_and_background_search_worker_indexes_added_folders() {
    let env = TestEnv::new();
    write_claude_session(
        &env.home_a.join(".claude"),
        "bg-a",
        "background added token",
        "2026-08-10T10:00:00Z",
    );
    write_claude_session(
        &env.home_b.join(".claude"),
        "bg-b",
        "background added token",
        "2026-08-10T10:01:00Z",
    );

    let exclude_file = env.path().join("held.json");
    fs::write(
        &exclude_file,
        json!({"version": 1, "sessions": [], "paths": []}).to_string(),
    )
    .unwrap();
    let config = env.path().join("config.toml");
    fs::write(
        &config,
        format!(
            concat!(
                "exclude_file = {exclude_file:?}\n",
                "[stores]\n",
                "claude = [{a:?}, {b:?}]\n",
                "codex = [{{ path = {codex_b:?}, title_index = false }}]\n",
            ),
            exclude_file = exclude_file,
            a = env.home_a.join(".claude"),
            b = env.home_b.join(".claude"),
            codex_b = env.home_b.join(".codex"),
        ),
    )
    .unwrap();

    let searched = run_json(
        env.cli(&env.home_a, Some(&config)),
        &[
            "search",
            "background added token",
            "--agent=claude",
            "--scope",
            "all",
        ],
        0,
    );
    assert_eq!(searched["incomplete"], false);
    assert_eq!(searched["data"]["count"], 2);
    wait_for_search_worker(&env.index);

    let db = Connection::open(env.index.join(DATABASE)).unwrap();
    let count: i64 = db
        .query_row(
            "SELECT count(*) FROM sessions WHERE agent='claude'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 2);

    let rebuilt = run_json(
        env.cli(&env.home_a, Some(&config)),
        &["index", "--coverage", "full", "--agent=claude"],
        0,
    );
    assert_eq!(rebuilt["incomplete"], false);
    let loaded = slimetrail::config::load(&config).unwrap();
    assert_eq!(loaded.coverage, slimetrail::Coverage::Full);
    assert_eq!(loaded.exclude_file, Some(exclude_file));
    assert_eq!(
        loaded.stores.claude,
        vec![env.home_a.join(".claude"), env.home_b.join(".claude")]
    );
    assert_eq!(
        loaded.stores.codex,
        vec![CodexStore::without_title_index(env.home_b.join(".codex"))]
    );
}

#[test]
fn multi_namespace_search_handles_negatives_recent_sort_and_nul_documents() {
    let env = TestEnv::new();
    write_claude_entries(
        &env.home_a.join(".claude"),
        "c-keep",
        &["multi_ns_token keep"],
        "2026-08-10T10:00:00Z",
    );
    write_claude_entries(
        &env.home_b.join(".claude"),
        "c-drop",
        &["multi_ns_token only positive here", "second entry drop_me"],
        "2026-08-10T10:01:00Z",
    );
    write_codex_entries(
        &env.home_b.join(".codex"),
        "x-drop",
        &["multi_ns_token only positive here", "second entry drop_me"],
        "2026-08-10T10:01:30Z",
        false,
    );
    write_codex_entries(
        &env.home_b.join(".codex"),
        "x-nul",
        &["multi_ns_token\0with_nul"],
        "2026-08-10T10:02:00Z",
        false,
    );

    let config = env.path().join("config.toml");
    fs::write(
        &config,
        format!(
            "[stores]\nclaude = [{ca:?}, {cb:?}]\ncodex = [{xb:?}]\n",
            ca = env.home_a.join(".claude"),
            cb = env.home_b.join(".claude"),
            xb = env.home_b.join(".codex"),
        ),
    )
    .unwrap();
    run_json(
        env.cli(&env.home_a, Some(&config)),
        &["index", "--agent=claude,codex"],
        0,
    );

    for sort in ["score", "recent"] {
        let searched = run_json(
            env.cli(&env.home_a, Some(&config)),
            &[
                "search",
                "multi_ns_token",
                "--not",
                "drop_me",
                "--sort",
                sort,
                "--agent=claude,codex",
                "--scope",
                "all",
            ],
            0,
        );
        assert_eq!(searched["incomplete"], false, "sort={sort}: {searched}");
        let refs: BTreeSet<String> = searched["data"]["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|hit| hit["ref"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(
            refs,
            BTreeSet::from(["claude:c-keep".into(), "codex:x-nul".into()]),
            "sort={sort}"
        );
    }
}

#[test]
fn excluded_path_in_unselected_added_store_is_not_reported_unmatched() {
    let env = TestEnv::new();
    let added_claude_file = write_claude_session(
        &env.home_b.join(".claude"),
        "c-secret",
        "secret claude",
        "2026-08-10T10:00:00Z",
    );
    write_codex_session(
        &env.home_a.join(".codex"),
        "x-vis",
        "visible codex",
        "2026-08-10T10:00:00Z",
        false,
    );
    let exclude_file = env.path().join("held.json");
    fs::write(
        &exclude_file,
        json!({"version": 1, "sessions": [], "paths": [added_claude_file]}).to_string(),
    )
    .unwrap();
    let config = env.path().join("config.toml");
    fs::write(
        &config,
        format!(
            "exclude_file = {exclude_file:?}\n[stores]\nclaude = [{cb:?}]\n",
            cb = env.home_b.join(".claude"),
        ),
    )
    .unwrap();

    let codex_only = run_json(
        env.cli(&env.home_a, Some(&config)),
        &["search", "visible", "--agent=codex", "--scope", "all"],
        0,
    );
    assert_eq!(codex_only["incomplete"], false);
    assert_eq!(codex_only["data"]["count"], 1);
    assert!(
        !codex_only["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["code"] == "sessions_excluded"),
        "path inside unselected added Claude store must not be reported unmatched: {codex_only}"
    );
}

#[test]
fn antigravity_parent_lineage_and_mixed_legacy_agent_forget_cover_added_folders() {
    let env = TestEnv::new();
    let legacy_claude = write_claude_session(
        &env.home_a.join(".claude"),
        "legacy-claude",
        "LEGACY_CLAUDE_CANARY",
        "2026-08-10T10:00:00Z",
    );
    run_json(env.cli(&env.home_a, None), &["index", "--agent=claude"], 0);
    assert!(raw_index_contains(&env.index, b"LEGACY_CLAUDE_CANARY"));

    let agy_a = env.home_a.join(".gemini/antigravity-cli");
    let agy_b = env.home_b.join(".gemini/antigravity-cli");
    write_antigravity_session(&agy_a, "agy-keep", "KEEP_AGY_TOKEN");
    let db_b = support::antigravity_summary_at(&agy_b);
    support::antigravity_legacy_at(&agy_b, &db_b, "agy-parent", "PARENT_AGY_CANARY");
    support::antigravity_legacy_at(&agy_b, &db_b, "agy-child", "CHILD_AGY_CANARY");
    db_b.execute(
        "INSERT INTO conversation_parents VALUES('agy-child','agy-parent')",
        [],
    )
    .unwrap();
    drop(db_b);

    let config = env.path().join("config.toml");
    fs::write(
        &config,
        format!("[stores]\nantigravity = [{agy_a:?}, {agy_b:?}]\n"),
    )
    .unwrap();
    let indexed = run_json(
        env.cli(&env.home_a, Some(&config)),
        &["index", "--agent=antigravity"],
        0,
    );
    assert_eq!(indexed["data"]["discovered"], 3);
    assert!(raw_index_contains(&env.index, b"CHILD_AGY_CANARY"));

    let exclude_file = env.path().join("mixed-held.json");
    fs::write(
        &exclude_file,
        json!({
            "version": 1,
            "sessions": ["antigravity:agy-parent"],
            "paths": [legacy_claude]
        })
        .to_string(),
    )
    .unwrap();
    let forgotten = run_json(
        env.cli(&env.home_a, None),
        &["forget", "--exclude-file", exclude_file.to_str().unwrap()],
        0,
    );
    assert_eq!(forgotten["data"]["removed"], 3);
    assert!(!raw_index_contains(&env.index, b"LEGACY_CLAUDE_CANARY"));
    assert!(!raw_index_contains(&env.index, b"PARENT_AGY_CANARY"));
    assert!(!raw_index_contains(&env.index, b"CHILD_AGY_CANARY"));
    assert!(raw_index_contains(&env.index, b"KEEP_AGY_TOKEN"));
}

#[test]
fn symlink_parent_traversal_store_path_still_scrubs_subagent_exclusions() {
    let env = TestEnv::new();
    let dir_a = env.path().join("dir_a");
    let dir_b_nested = env.path().join("dir_b/nested");
    fs::create_dir_all(&dir_a).unwrap();
    fs::create_dir_all(&dir_b_nested).unwrap();
    symlink(&dir_b_nested, dir_a.join("link")).unwrap();

    let dir_b = env.path().join("dir_b");
    let subagent_dir = dir_b.join("projects/app/parent-1/subagents");
    fs::create_dir_all(&subagent_dir).unwrap();
    fs::write(
        subagent_dir.join("agent-sub1.jsonl"),
        json!({
            "type": "user",
            "sessionId": "sub-1",
            "agentId": "sub1",
            "cwd": "/fixture/project",
            "message": {"content": "SUBAGENT_SYMLINK_CANARY_111"}
        })
        .to_string()
            + "\n",
    )
    .unwrap();

    let config = env.path().join("config.toml");
    fs::write(
        &config,
        format!("[stores]\nclaude = [{:?}]\n", dir_a.join("link/..")),
    )
    .unwrap();
    run_json(
        env.cli(&env.home_a, Some(&config)),
        &["index", "--agent=claude"],
        0,
    );
    assert!(raw_index_contains(
        &env.index,
        b"SUBAGENT_SYMLINK_CANARY_111"
    ));

    let exclude_file = env.path().join("forget.json");
    fs::write(
        &exclude_file,
        json!({"version": 1, "sessions": ["claude:parent-1"], "paths": []}).to_string(),
    )
    .unwrap();
    let forgotten = run_json(
        env.cli(&env.home_a, Some(&config)),
        &["forget", "--exclude-file", exclude_file.to_str().unwrap()],
        0,
    );
    assert_eq!(forgotten["data"]["removed"], 1);
    assert!(!raw_index_contains(
        &env.index,
        b"SUBAGENT_SYMLINK_CANARY_111"
    ));
}

#[test]
fn unrelated_excluded_path_never_hides_or_forgets_cursor_sessions_with_stores() {
    let env = TestEnv::new();
    write_cursor_session(
        &env.home_a.join(".cursor"),
        "chat-keep",
        "CURSOR_KEEP_CANARY",
    );
    write_claude_session(
        &env.home_b.join(".claude"),
        "c-1",
        "claude text",
        "2026-08-10T10:00:00Z",
    );
    let arch1 = env.path().join("arch1");
    let arch2 = env.path().join("arch2");
    fs::create_dir_all(&arch1).unwrap();
    fs::create_dir_all(&arch2).unwrap();

    let unrelated = env.path().join("unrelated/chat-keep");
    let exclude_file = env.path().join("held.json");
    fs::write(
        &exclude_file,
        json!({"version": 1, "sessions": [], "paths": [unrelated]}).to_string(),
    )
    .unwrap();
    let config = env.path().join("config.toml");
    fs::write(
        &config,
        format!(
            "exclude_file = {exclude_file:?}\n[stores]\nclaude = [{cb:?}]\narchive = [{arch1:?}, {arch2:?}]\n",
            cb = env.home_b.join(".claude"),
        ),
    )
    .unwrap();

    let mut index_cmd = env.cli(&env.home_a, Some(&config));
    index_cmd.current_dir(env.path());
    let indexed = run_json(index_cmd, &["index", "--agent=cursor"], 0);
    assert_eq!(indexed["data"]["discovered"], 1);
    assert!(raw_index_contains(&env.index, b"CURSOR_KEEP_CANARY"));

    let forgotten = run_json(
        env.cli(&env.home_a, Some(&config)),
        &["forget", "--exclude-file", exclude_file.to_str().unwrap()],
        0,
    );
    assert_eq!(forgotten["data"]["removed"], 0);
    assert!(raw_index_contains(&env.index, b"CURSOR_KEEP_CANARY"));
}

fn populate_archive_fixtures(root: &Path) -> (PathBuf, PathBuf) {
    let staging = root.join("staging");
    let arch1 = root.join("arch1");
    let arch2 = root.join("arch2");
    fs::create_dir_all(arch1.join("c")).unwrap();
    fs::create_dir_all(arch2.join("c")).unwrap();

    let c1 = write_claude_session(
        &staging,
        "arch-one",
        "archive one token",
        "2026-08-10T10:00:00Z",
    );
    let c2 = write_claude_session(
        &staging,
        "arch-two",
        "archive two token",
        "2026-08-10T10:01:00Z",
    );
    let dup_old = write_claude_session(
        &staging.join("old"),
        "arch-dup",
        "dup archive older",
        "2026-08-10T10:02:00Z",
    );
    let dup_new = write_claude_session(
        &staging.join("new"),
        "arch-dup",
        "dup archive newer",
        "2026-08-10T10:02:00Z",
    );
    fs::copy(&c1, arch1.join("c/arch-one.jsonl")).unwrap();
    fs::copy(&c2, arch2.join("c/arch-two.jsonl")).unwrap();
    let arch1_dup = arch1.join("c/arch-dup.jsonl");
    let arch2_dup = arch2.join("c/arch-dup.jsonl");
    fs::copy(&dup_old, &arch1_dup).unwrap();
    fs::copy(&dup_new, &arch2_dup).unwrap();
    File::options()
        .write(true)
        .open(&arch1_dup)
        .unwrap()
        .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000))
        .unwrap();
    File::options()
        .write(true)
        .open(&arch2_dup)
        .unwrap()
        .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000))
        .unwrap();
    fs::write(
        arch2.join("c/agy-arch.jsonl"),
        format!(
            "{}\n",
            json!({
                "step_index": 0,
                "source": "USER_EXPLICIT",
                "type": "USER_INPUT",
                "status": "DONE",
                "created_at": "2026-08-10T10:03:00Z",
                "content": "<USER_REQUEST>archived antigravity token</USER_REQUEST>"
            })
        ),
    )
    .unwrap();
    (arch1, arch2)
}

fn assert_read_and_tail_contain(env: &TestEnv, config: &Path, pairs: &[(&str, &str)]) {
    for &(reference, expected_text) in pairs {
        let read = run_json(env.cli(&env.home_a, Some(config)), &["read", reference], 0);
        assert!(
            read["data"]["body"]
                .as_str()
                .unwrap()
                .contains(expected_text),
            "{reference}: {read}"
        );
        let tailed = run_json(env.cli(&env.home_a, Some(config)), &["tail", reference], 0);
        assert!(
            tailed["data"]["entries"]
                .to_string()
                .contains(expected_text),
            "{reference}: {tailed}"
        );
    }
}

#[test]
fn configured_archives_cover_unique_overflow_excluded_missing_and_archived_duplicates() {
    let env = TestEnv::new();
    let (arch1, arch2) = populate_archive_fixtures(env.path());
    fs::create_dir_all(env.home_a.join(".claude/projects")).unwrap();
    write_devin_session(
        &env.home_a.join(".local/share/devin"),
        "devin-keep",
        "devin token",
    );
    write_antigravity_session(
        &env.home_a.join(".gemini/antigravity-cli"),
        "agy-live",
        "live agy",
    );
    let excluded_missing_arch = env.path().join("excluded-missing-archive");
    let exclude_file = env.path().join("held.json");
    fs::write(
        &exclude_file,
        json!({"version": 1, "sessions": [], "paths": [excluded_missing_arch]}).to_string(),
    )
    .unwrap();
    run_json(
        env.cli(&env.home_a, None),
        &[
            "index",
            "--agent=devin",
            "--exclude-file",
            exclude_file.to_str().unwrap(),
        ],
        0,
    );

    let config = env.path().join("arch-only.toml");
    fs::write(
        &config,
        format!(
            "exclude_file = {exclude_file:?}\n[stores]\narchive = [{arch1:?}, {arch2:?}, {excluded_missing_arch:?}]\n"
        ),
    )
    .unwrap();

    let devin = run_json(
        env.cli(&env.home_a, Some(&config)),
        &["index", "--agent=devin"],
        0,
    );
    assert_eq!(devin["data"]["reused"], 1);
    assert_eq!(devin["data"]["reparsed"], 0);

    let indexed = run_json(
        env.cli(&env.home_a, Some(&config)),
        &["index", "--agent=claude,antigravity"],
        0,
    );
    assert_eq!(indexed["incomplete"], false, "{indexed}");
    assert_eq!(indexed["data"]["discovered"], 5);
    let listed = run_json(
        env.cli(&env.home_a, Some(&config)),
        &["sessions", "--agent=claude,antigravity", "--scope", "all"],
        0,
    );
    assert_eq!(
        ref_set(&listed, "sessions"),
        BTreeSet::from([
            "antigravity:agy-arch".into(),
            "antigravity:agy-live".into(),
            "claude:arch-dup".into(),
            "claude:arch-one".into(),
            "claude:arch-two".into(),
        ])
    );
    assert_read_and_tail_contain(
        &env,
        &config,
        &[
            ("claude:arch-two", "archive two token"),
            ("claude:arch-dup", "dup archive newer"),
            ("antigravity:agy-arch", "archived antigravity token"),
        ],
    );

    let missing_arch = env.path().join("missing-only-archive");
    let missing_cfg = env.path().join("missing-arch.toml");
    fs::write(
        &missing_cfg,
        format!("[stores]\narchive = [{missing_arch:?}]\n"),
    )
    .unwrap();
    let incomplete = run_json(
        env.cli_in(
            &env.home_a,
            Some(&missing_cfg),
            &env.path().join("idx-miss"),
        ),
        &["index", "--agent=claude"],
        1,
    );
    assert_eq!(incomplete["incomplete"], true);
    assert!(
        has_diagnostic(&incomplete, "source_unavailable"),
        "{incomplete}"
    );
}

#[test]
fn unindexed_read_entries_append_refresh_and_store_removal_work_on_added_folders() {
    let env = TestEnv::new();
    write_claude_session(
        &env.home_a.join(".claude"),
        "stay-a",
        "stay token",
        "2026-08-10T10:00:00Z",
    );
    let added_file = write_claude_session(
        &env.home_b.join(".claude"),
        "grow-b",
        "initial added text",
        "2026-08-10T10:01:00Z",
    );
    let config = env.path().join("config.toml");
    fs::write(
        &config,
        format!(
            "[stores]\nclaude = [{a:?}, {b:?}]\n",
            a = env.home_a.join(".claude"),
            b = env.home_b.join(".claude"),
        ),
    )
    .unwrap();

    let live_read = run_json(
        env.cli(&env.home_a, Some(&config)),
        &["read", "claude:grow-b"],
        0,
    );
    assert!(
        live_read["data"]["body"]
            .as_str()
            .unwrap()
            .contains("initial added text"),
        "{live_read}"
    );
    let live_entries = run_json(
        env.cli(&env.home_a, Some(&config)),
        &["entries", "claude:grow-b"],
        0,
    );
    assert_eq!(live_entries["data"]["entries"].as_array().unwrap().len(), 2);

    run_json(
        env.cli(&env.home_a, Some(&config)),
        &["index", "--agent=claude"],
        0,
    );
    let mut handle = OpenOptions::new().append(true).open(&added_file).unwrap();
    writeln!(
        handle,
        "{}",
        json!({
            "type": "user",
            "sessionId": "grow-b",
            "uuid": "grow-b-m3",
            "cwd": "/fixture/project",
            "timestamp": "2026-08-10T10:05:00Z",
            "message": {"content": "APPENDED_TURN_CANARY"}
        })
    )
    .unwrap();
    drop(handle);

    let incremental = run_json(
        env.cli(&env.home_a, Some(&config)),
        &["index", "--agent=claude"],
        0,
    );
    assert_eq!(incremental["data"]["reused"], 1);
    assert_eq!(incremental["data"]["reparsed"], 1);

    let searched = run_json(
        env.cli(&env.home_a, Some(&config)),
        &[
            "search",
            "APPENDED_TURN_CANARY",
            "--agent=claude",
            "--scope",
            "all",
        ],
        0,
    );
    assert_eq!(searched["data"]["count"], 1);
    assert_eq!(searched["data"]["results"][0]["ref"], "claude:grow-b");

    fs::write(
        &config,
        format!(
            "[stores]\nclaude = [{a:?}]\n",
            a = env.home_a.join(".claude")
        ),
    )
    .unwrap();
    let narrowed = run_json(
        env.cli(&env.home_a, Some(&config)),
        &["sessions", "--agent=claude", "--scope", "all"],
        0,
    );
    assert_eq!(
        ref_set(&narrowed, "sessions"),
        BTreeSet::from(["claude:stay-a".into()])
    );
}

#[test]
fn antigravity_overflow_archive_respects_parent_lineage_exclusions() {
    let env = TestEnv::new();
    let agy_a = env.home_a.join(".gemini/antigravity-cli");
    let agy_b = env.home_b.join(".gemini/antigravity-cli");
    let db = support::antigravity_summary_at(&agy_a);
    support::antigravity_legacy_at(&agy_a, &db, "agy-keep", "VISIBLE_AGY_OVERFLOW_TOKEN");
    support::antigravity_legacy_at(&agy_a, &db, "agy-parent", "HELD_PARENT_AGY_TOKEN");
    db.execute(
        "INSERT INTO conversation_parents VALUES('agy-child','agy-parent')",
        [],
    )
    .unwrap();
    drop(db);
    write_antigravity_session(&agy_b, "agy-keep-b", "VISIBLE_AGY_B_TOKEN");

    let arch1 = env.path().join("arch1");
    let arch2 = env.path().join("arch2");
    fs::create_dir_all(&arch1).unwrap();
    fs::create_dir_all(arch2.join("c")).unwrap();
    for (name, content) in [
        ("agy-child.jsonl", "HELD_OVERFLOW_CHILD_CANARY_777"),
        ("agy-vis-arch.jsonl", "VISIBLE_OVERFLOW_ARCH_TOKEN"),
    ] {
        fs::write(
            arch2.join("c").join(name),
            format!(
                "{}\n",
                json!({
                    "step_index": 0,
                    "source": "USER_EXPLICIT",
                    "type": "USER_INPUT",
                    "status": "DONE",
                    "created_at": "2026-08-10T10:03:00Z",
                    "content": format!("<USER_REQUEST>{content}</USER_REQUEST>")
                })
            ),
        )
        .unwrap();
    }

    let exclude_file = env.path().join("held.json");
    fs::write(
        &exclude_file,
        json!({"version": 1, "sessions": ["antigravity:agy-parent"], "paths": []}).to_string(),
    )
    .unwrap();
    let config = env.path().join("config.toml");
    fs::write(
        &config,
        format!(
            "exclude_file = {exclude_file:?}\n[stores]\nantigravity = [{agy_a:?}, {agy_b:?}]\narchive = [{arch1:?}, {arch2:?}]\n"
        ),
    )
    .unwrap();

    let indexed = run_json(
        env.cli(&env.home_a, Some(&config)),
        &["index", "--agent=antigravity"],
        0,
    );
    assert_eq!(indexed["incomplete"], false, "{indexed}");
    assert_eq!(indexed["data"]["discovered"], 3);
    assert!(!raw_index_contains(
        &env.index,
        b"HELD_OVERFLOW_CHILD_CANARY_777"
    ));
    assert!(!raw_index_contains(&env.index, b"HELD_PARENT_AGY_TOKEN"));

    let listed = run_json(
        env.cli(&env.home_a, Some(&config)),
        &["sessions", "--agent=antigravity", "--scope", "all"],
        0,
    );
    assert_eq!(
        ref_set(&listed, "sessions"),
        BTreeSet::from([
            "antigravity:agy-keep".into(),
            "antigravity:agy-keep-b".into(),
            "antigravity:agy-vis-arch".into(),
        ])
    );

    let searched = run_json(
        env.cli(&env.home_a, Some(&config)),
        &[
            "search",
            "HELD_OVERFLOW_CHILD_CANARY_777",
            "--agent=antigravity",
            "--scope",
            "all",
        ],
        0,
    );
    assert_eq!(searched["data"]["count"], 0);

    let tailed = env
        .cli(&env.home_a, Some(&config))
        .args(["tail", "antigravity:agy-child"])
        .output()
        .unwrap();
    assert_eq!(tailed.status.code(), Some(2));
    assert!(!raw_index_contains(
        &env.index,
        b"HELD_OVERFLOW_CHILD_CANARY_777"
    ));
}

#[test]
fn never_installed_default_agents_complete_cleanly_across_commands() {
    let env = TestEnv::new();
    write_claude_session(
        &env.home_a.join(".claude"),
        "only-claude",
        "only installed agent needle",
        "2026-08-10T10:00:00Z",
    );

    let indexed = run_json(env.cli(&env.home_a, None), &["index"], 0);
    assert_eq!(indexed["incomplete"], false, "{indexed}");
    assert_eq!(indexed["diagnostics"], json!([]), "{indexed}");
    assert_eq!(indexed["data"]["discovered"], 1);

    let searched = run_json(
        env.cli(&env.home_a, None),
        &["search", "only installed agent needle", "--scope", "all"],
        0,
    );
    assert_eq!(searched["incomplete"], false, "{searched}");
    let search_codes: Vec<&str> = searched["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["code"].as_str().unwrap())
        .collect();
    assert_eq!(search_codes, ["search_coverage"], "{searched}");
    assert_eq!(
        ref_set(&searched, "results"),
        BTreeSet::from(["claude:only-claude".into()])
    );

    let listed = run_json(
        env.cli(&env.home_a, None),
        &["sessions", "--scope", "all"],
        0,
    );
    assert_eq!(listed["incomplete"], false, "{listed}");
    assert_eq!(listed["diagnostics"], json!([]), "{listed}");
    assert_eq!(
        ref_set(&listed, "sessions"),
        BTreeSet::from(["claude:only-claude".into()])
    );

    let timed = run_json(
        env.cli(&env.home_a, None),
        &[
            "timeline",
            "--scope",
            "all",
            "--since",
            "2026-08-09",
            "--until",
            "2026-08-11",
        ],
        0,
    );
    assert_eq!(timed["incomplete"], false, "{timed}");
    assert_eq!(timed["diagnostics"], json!([]), "{timed}");
    assert_eq!(
        ref_set(&timed, "sessions"),
        BTreeSet::from(["claude:only-claude".into()])
    );
}

#[test]
fn missing_configured_store_reports_unavailable_and_keeps_indexed_rows() {
    let env = TestEnv::new();
    let extra_claude = env.path().join("extra-claude");
    let extra_devin = env.path().join("extra-devin");
    write_claude_session(
        &extra_claude,
        "named-claude",
        "retained named needle",
        "2026-08-10T10:00:00Z",
    );
    write_devin_session(&extra_devin, "named-devin", "retained named needle");

    let config = env.path().join("config.toml");
    fs::write(
        &config,
        format!("[stores]\nclaude = [{extra_claude:?}]\ndevin = [{extra_devin:?}]\n"),
    )
    .unwrap();

    let first = run_json(env.cli(&env.home_a, Some(&config)), &["index"], 0);
    assert_eq!(first["incomplete"], false, "{first}");
    assert_eq!(first["data"]["discovered"], 2);

    fs::remove_dir_all(&extra_claude).unwrap();
    fs::remove_dir_all(&extra_devin).unwrap();

    let expected_refs = BTreeSet::from(["claude:named-claude".into(), "devin:named-devin".into()]);

    let reindexed = run_json(env.cli(&env.home_a, Some(&config)), &["index"], 1);
    assert_eq!(reindexed["incomplete"], true, "{reindexed}");
    assert_eq!(reindexed["data"]["removed"], 0, "{reindexed}");
    let reindex_diags = reindexed["diagnostics"].as_array().unwrap();
    assert_eq!(reindex_diags.len(), 2, "{reindexed}");
    for expected in ["extra-claude", "extra-devin"] {
        assert!(
            reindex_diags.iter().any(|d| {
                d["code"] == "source_unavailable"
                    && d["source"].as_str().is_some_and(|s| s.contains(expected))
            }),
            "missing diagnostic for {expected}: {reindex_diags:?}"
        );
    }

    let listed = run_json(
        env.cli(&env.home_a, Some(&config)),
        &["sessions", "--scope", "all"],
        1,
    );
    assert_eq!(listed["incomplete"], true, "{listed}");
    assert!(has_diagnostic(&listed, "source_unavailable"), "{listed}");
    assert_eq!(ref_set(&listed, "sessions"), expected_refs);

    let timed = run_json(
        env.cli(&env.home_a, Some(&config)),
        &[
            "timeline",
            "--scope",
            "all",
            "--since",
            "2026-08-09",
            "--until",
            "2026-08-11",
        ],
        1,
    );
    assert_eq!(timed["incomplete"], true, "{timed}");
    assert!(has_diagnostic(&timed, "source_unavailable"), "{timed}");
    assert_eq!(ref_set(&timed, "sessions"), expected_refs);

    let searched = run_json(
        env.cli(&env.home_a, Some(&config)),
        &["search", "retained named needle", "--scope", "all"],
        1,
    );
    assert_eq!(searched["incomplete"], true, "{searched}");
    assert!(
        has_diagnostic(&searched, "source_unavailable"),
        "{searched}"
    );
    assert_eq!(ref_set(&searched, "results"), expected_refs);
}

#[test]
fn existing_empty_configured_stores_are_complete_and_missing_all_agents_fail() {
    let env = TestEnv::new();
    let agents = [
        "antigravity",
        "claude",
        "codex",
        "cursor",
        "devin",
        "droid",
        "opencode",
        "pi",
    ];
    let mut toml = String::from("[stores]\n");
    for name in agents.into_iter().chain(["archive"]) {
        let dir = env.path().join(format!("empty-{name}"));
        fs::create_dir_all(&dir).unwrap();
        if name == "antigravity" {
            let _ = support::antigravity_summary_at(&dir);
        }
        writeln!(toml, "{name} = [{dir:?}]").unwrap();
    }
    let config = env.path().join("empty-stores.toml");
    fs::write(&config, toml).unwrap();

    let indexed = run_json(env.cli(&env.home_a, Some(&config)), &["index"], 0);
    assert_eq!(indexed["incomplete"], false, "{indexed}");
    assert_eq!(indexed["diagnostics"], json!([]), "{indexed}");
    assert_eq!(indexed["data"]["discovered"], 0);

    let mut missing_toml = String::from("[stores]\n");
    for name in agents {
        let missing = env.path().join(format!("missing-{name}"));
        writeln!(missing_toml, "{name} = [{missing:?}]").unwrap();
    }
    let missing_config = env.path().join("missing-all-stores.toml");
    fs::write(&missing_config, missing_toml).unwrap();
    let missing_all = run_json(
        env.cli_in(
            &env.home_a,
            Some(&missing_config),
            &env.path().join("idx-missing-all"),
        ),
        &["index"],
        1,
    );
    assert_eq!(missing_all["incomplete"], true, "{missing_all}");
    let missing_diags = missing_all["diagnostics"].as_array().unwrap();
    assert_eq!(missing_diags.len(), agents.len(), "{missing_all}");
    for name in agents {
        assert!(
            missing_diags.iter().any(|d| {
                d["code"] == "source_unavailable"
                    && d["agent"] == name
                    && d["source"]
                        .as_str()
                        .is_some_and(|s| s.contains(&format!("missing-{name}")))
            }),
            "missing diagnostic for {name}: {missing_diags:?}"
        );
    }
}

#[test]
fn dangling_file_and_unreadable_configured_stores_report_once() {
    let env = TestEnv::new();
    let dangling = env.path().join("dangling-claude");
    symlink(env.path().join("nonexistent-target"), &dangling).unwrap();
    let not_a_dir = env.path().join("file-pi");
    fs::write(&not_a_dir, "not a directory").unwrap();
    let real_locked = env.path().join("real-locked-claude");
    fs::create_dir_all(&real_locked).unwrap();
    let link_locked = env.path().join("link-locked-claude");
    symlink(&real_locked, &link_locked).unwrap();
    let _locked_guard = RestoreMode::lock(&real_locked);
    let exec_only = env.path().join("exec-only-droid");
    fs::create_dir_all(&exec_only).unwrap();
    fs::set_permissions(&exec_only, fs::Permissions::from_mode(0o111)).unwrap();
    let _exec_guard = RestoreMode {
        path: exec_only.clone(),
        mode: 0o700,
    };

    let bad_config = env.path().join("bad-stores.toml");
    fs::write(
        &bad_config,
        format!(
            "[stores]\nclaude = [{dangling:?}, {link_locked:?}]\npi = [{not_a_dir:?}]\ndroid = [{exec_only:?}]\n"
        ),
    )
    .unwrap();

    let bad = run_json(
        env.cli_in(
            &env.home_a,
            Some(&bad_config),
            &env.path().join("idx-bad-stores"),
        ),
        &["index", "--agent=claude,pi,droid"],
        1,
    );
    assert_eq!(bad["incomplete"], true, "{bad}");
    let diags = bad["diagnostics"].as_array().unwrap();
    assert_eq!(diags.len(), 4, "{bad}");
    for expected in [
        "dangling-claude",
        "real-locked-claude",
        "file-pi",
        "exec-only-droid",
    ] {
        assert!(
            diags.iter().any(|d| {
                d["code"] == "source_unavailable"
                    && d["source"].as_str().is_some_and(|s| s.contains(expected))
            }),
            "missing diagnostic for {expected}: {diags:?}"
        );
    }
}

#[test]
fn excluded_missing_or_locked_configured_store_is_skipped_without_source_unavailable() {
    let env = TestEnv::new();
    let missing_claude = env.path().join("excluded-missing-claude");
    let locked_pi = env.path().join("excluded-locked-pi");
    fs::create_dir_all(&locked_pi).unwrap();
    let _locked = RestoreMode::lock(&locked_pi);
    let exclude_file = env.path().join("exclude.json");
    fs::write(
        &exclude_file,
        json!({
            "version": 1,
            "sessions": [],
            "paths": [missing_claude, locked_pi],
        })
        .to_string(),
    )
    .unwrap();
    let config = env.path().join("excluded-store.toml");
    fs::write(
        &config,
        format!(
            "exclude_file = {exclude_file:?}\n[stores]\nclaude = [{missing_claude:?}]\npi = [{locked_pi:?}]\n"
        ),
    )
    .unwrap();

    let indexed = run_json(
        env.cli(&env.home_a, Some(&config)),
        &["index", "--agent=claude,pi"],
        0,
    );
    assert_eq!(indexed["incomplete"], false, "{indexed}");
    let diags = indexed["diagnostics"].as_array().unwrap();
    assert_eq!(diags.len(), 1, "{indexed}");
    assert_eq!(diags[0]["code"], "sessions_excluded");
    assert_eq!(
        diags[0]["message"],
        "Sessions or files on the exclusion list were left out"
    );
}
