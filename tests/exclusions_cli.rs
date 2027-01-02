use rusqlite::Connection;
use serde_json::{Value, json};
use std::{
    fs::{self, File, TryLockError},
    path::{Path, PathBuf},
    process::{Command, Output},
    time::{Duration, Instant},
};
use tempfile::TempDir;

const HIDDEN: &str = "held-0001";
const SHOWN: &str = "open-0002";

struct Fixture {
    temp: TempDir,
}

impl Fixture {
    fn new() -> Self {
        let fixture = Self {
            temp: tempfile::tempdir().unwrap(),
        };
        fixture.session(SHOWN, "harmless words");
        fixture.session(HIDDEN, "leakedword");
        fixture
    }

    fn at(&self, path: &str) -> PathBuf {
        self.temp.path().join(path)
    }

    fn write(&self, path: &str, text: &str) -> PathBuf {
        let path = self.at(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap();
        path
    }

    fn session(&self, id: &str, text: &str) -> PathBuf {
        let record = json!({"type":"user","sessionId":id,"uuid":"u1","cwd":"/fixture/project","timestamp":"2026-08-10T10:00:00Z","message":{"role":"user","content":text}});
        self.write(
            &format!(".claude/projects/app-{id}/{id}.jsonl"),
            &format!("{record}\n"),
        )
    }

    fn list(&self, name: &str, sessions: &[&str], paths: &[&str]) -> String {
        let list = json!({"version": 1, "sessions": sessions, "paths": paths});
        self.write(name, &list.to_string())
            .to_str()
            .unwrap()
            .to_owned()
    }

    fn config(&self, text: &str) -> PathBuf {
        self.write(".config/slimetrail/config.toml", text)
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_slimetrail"));
        command
            .env_clear()
            .env("HOME", self.temp.path())
            .env("XDG_DATA_HOME", self.at("data"))
            .env("TMPDIR", self.temp.path())
            .env("TZ", "UTC")
            .current_dir(self.temp.path())
            .args(["--index-dir", self.at("index").to_str().unwrap()])
            .args(["--agent", "claude", "--scope", "all"])
            .args(args);
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    #[cfg(feature = "test-hooks")]
    fn json_with_env(&self, args: &[&str], env: &[(&str, &str)], code: i32) -> Value {
        let mut command = self.command(&[args, &["--format", "json"]].concat());
        for (key, value) in env {
            command.env(key, value);
        }
        let output = command.output().unwrap();
        assert_eq!(
            output.status.code(),
            Some(code),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn json(&self, args: &[&str], code: i32) -> Value {
        let output = self.run(&[args, &["--format", "json"]].concat());
        assert_eq!(
            output.status.code(),
            Some(code),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn sessions(&self, args: &[&str]) -> Vec<String> {
        let found = self.json(&[&["sessions"], args].concat(), 0);
        found["data"]["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|session| session["id"].as_str().unwrap().to_owned())
            .collect()
    }

    fn indexed(&self) -> Vec<String> {
        let Ok(connection) = Connection::open(self.at("index").join(slimetrail::index::DATABASE))
        else {
            return Vec::new();
        };
        let Ok(mut statement) = connection.prepare("SELECT id FROM sessions ORDER BY id") else {
            return Vec::new();
        };
        statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    fn wait_for_worker(&self) {
        let Ok(lease) = File::open(self.at("index/search-refresh.lock")) else {
            return;
        };
        let started = Instant::now();
        while matches!(lease.try_lock(), Err(TryLockError::WouldBlock)) {
            assert!(started.elapsed() < Duration::from_secs(20));
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

fn codes(value: &Value) -> Vec<&str> {
    value["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .map(|diagnostic| diagnostic["code"].as_str().unwrap())
        .collect()
}

fn rejects(name: &str, text: Option<&str>) {
    for key in [false, true] {
        let fixture = Fixture::new();
        let list = fixture.at("list.json");
        if let Some(text) = text {
            fs::write(&list, text).unwrap();
        }
        let path = list.to_str().unwrap();
        let written = if key {
            format!("exclude_file = \"{path}\"\n")
        } else {
            "coverage = \"compact\"\n".to_owned()
        };
        let config = fixture.config(&written);
        let flag: &[&str] = if key { &[] } else { &["--exclude-file", path] };
        for command in [
            &["index", "--coverage", "full"][..],
            &["search", "leakedword"],
            &["tail", "claude:open-0002"],
            &["forget"],
        ] {
            let failed = fixture.json(&[command, flag].concat(), 2);
            assert_eq!(failed["data"], Value::Null, "{name}");
            assert_eq!(codes(&failed), ["fatal"], "{name}");
            let message = failed["diagnostics"][0]["message"].as_str().unwrap();
            assert!(message.contains(path), "{name}: {message}");
        }
        assert!(!fixture.at("index").exists(), "{name}");
        assert_eq!(fs::read_to_string(config).unwrap(), written, "{name}");
    }
}

#[test]
fn a_missing_or_malformed_list_stops_the_run_before_anything_is_read() {
    std::thread::scope(|scope| {
        for (name, text) in [
            ("missing file", None),
            ("bad JSON", Some("{")),
            (
                "unknown key",
                Some(r#"{"version":1,"sessions":[],"paths":[],"more":[]}"#),
            ),
            (
                "unknown version",
                Some(r#"{"version":2,"sessions":[],"paths":[]}"#),
            ),
            (
                "unknown agent",
                Some(r#"{"version":1,"sessions":["other:one"],"paths":[]}"#),
            ),
            (
                "relative path",
                Some(r#"{"version":1,"sessions":[],"paths":["one"]}"#),
            ),
        ] {
            scope.spawn(move || rejects(name, text));
        }
    });
}

#[test]
fn an_exclusion_is_reported_without_changing_the_exit_code() {
    let fixture = Fixture::new();
    let list = fixture.list("list.json", &["claude:held-0001"], &[]);
    let output = fixture.run(&["search", "words", "--exclude-file", &list]);
    assert_eq!(output.status.code(), Some(0));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("sessions_excluded: "), "{stderr}");
    let found = fixture.json(&["sessions", "--exclude-file", "list.json"], 0);
    assert_eq!(found["incomplete"], false);
    assert_eq!(codes(&found), ["sessions_excluded"]);
}

#[test]
fn a_listed_folder_may_end_in_a_slash() {
    for ending in ["", "/"] {
        let fixture = Fixture::new();
        let folder = fixture.at(".claude/projects/app-held-0001");
        let folder = format!("{}{ending}", folder.to_str().unwrap());
        let list = fixture.list("list.json", &[], &[&folder]);
        assert_eq!(fixture.sessions(&["--exclude-file", &list]), [SHOWN]);
    }
}

#[test]
fn the_flag_and_the_config_key_add_up_and_coverage_keeps_the_key() {
    let fixture = Fixture::new();
    fixture.session("third-0003", "more words");
    let flagged = fixture.list("flag.json", &["claude:third-0003"], &[]);
    let configured = fixture.list("config.json", &["claude:held-0001"], &[]);
    let config = fixture.config(&format!("exclude_file = \"{configured}\"\n"));
    assert_eq!(fixture.sessions(&["--exclude-file", &flagged]), [SHOWN]);
    fixture.json(&["index", "--coverage", "full"], 0);
    let text = fs::read_to_string(config).unwrap();
    assert!(text.contains("coverage = \"full\""), "{text}");
    assert_eq!(fixture.sessions(&[]), [SHOWN, "third-0003"]);
}

#[test]
fn forget_reports_what_it_removed_and_needs_a_list() {
    let fixture = Fixture::new();
    fixture.json(&["index"], 0);
    assert_eq!(fixture.indexed(), [HIDDEN, SHOWN]);
    let refused = fixture.json(&["forget"], 2);
    let message = refused["diagnostics"][0]["message"].as_str().unwrap();
    assert!(message.contains("--exclude-file"), "{message}");
    let list = fixture.list("list.json", &["claude:held-0001"], &[]);
    let session = ["forget", "--exclude-file", &list, "--session", "claude:x"];
    let refused = fixture.json(&session, 2);
    let message = refused["diagnostics"][0]["message"].as_str().unwrap();
    assert!(message.contains("--session"), "{message}");
    let forgotten = fixture.json(&["forget", "--exclude-file", &list], 0);
    assert_eq!(
        forgotten["data"],
        json!({"removed": 1, "indexes_removed": 0, "unmatched": [], "unrecognized_files": []})
    );
    assert_eq!(fixture.indexed(), [SHOWN]);
}

#[test]
fn forget_names_what_it_did_not_match_or_does_not_know() {
    let fixture = Fixture::new();
    fixture.json(&["index"], 0);
    let backup = fixture.write("index/index-v8.sqlite3.bak", "copy");
    let sessions = ["claude:held-0001", "claude:held-9999", "pi:open-0002"];
    let list = fixture.list("list.json", &sessions, &["/nowhere/one.jsonl"]);
    let forgotten = fixture.json(&["forget", "--exclude-file", &list], 0);
    let backup = fs::canonicalize(backup).unwrap();
    assert_eq!(
        forgotten["data"],
        json!({
            "removed": 2,
            "indexes_removed": 0,
            "unmatched": ["claude:held-9999", "/nowhere/one.jsonl"],
            "unrecognized_files": [backup],
        })
    );
    assert!(backup.exists());
}

#[test]
fn a_search_waits_for_another_process_to_release_the_index_before_scrubbing() {
    let fixture = Fixture::new();
    fixture.json(&["index"], 0);
    let list = fixture.list("list.json", &["claude:held-0001"], &[]);
    let reader = File::open(fixture.at("index/lifecycle.lock")).unwrap();
    reader.lock_shared().unwrap();
    let mut child = fixture
        .command(&[
            "search",
            "words",
            "--exclude-file",
            &list,
            "--format",
            "json",
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert!(child.try_wait().unwrap().is_none());
    drop(reader);
    let output = child.wait_with_output().unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let found: Value = serde_json::from_slice(&output.stdout).unwrap();
    let ids: Vec<&str> = found["data"]["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|hit| hit["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, [SHOWN]);
    assert_eq!(fixture.indexed(), [SHOWN]);
    let leaked = fixture.json(&["search", "leakedword", "--exclude-file", &list], 0);
    assert_eq!(leaked["data"]["results"], json!([]));

    let exclusive = File::open(fixture.at("index/lifecycle.lock")).unwrap();
    exclusive.lock().unwrap();
    let mut waiting = fixture
        .command(&[
            "search",
            "words",
            "--exclude-file",
            &list,
            "--format",
            "json",
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert!(waiting.try_wait().unwrap().is_none());
    drop(exclusive);
    let output = waiting.wait_with_output().unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let found: Value = serde_json::from_slice(&output.stdout).unwrap();
    let ids: Vec<&str> = found["data"]["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|hit| hit["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, [SHOWN]);
}

#[cfg(feature = "test-hooks")]
#[test]
fn a_busy_index_stops_the_run_with_an_error() {
    let fixture = Fixture::new();
    fixture.json(&["index"], 0);
    let list = fixture.list("list.json", &["claude:held-0001"], &[]);
    let reader = File::open(fixture.at("index/lifecycle.lock")).unwrap();
    reader.lock_shared().unwrap();
    let env = [("SLIMETRAIL_TEST_LOCK_WAIT_MS", "200")];
    std::thread::scope(|scope| {
        for command in [&["search", "leakedword"][..], &["tail", "claude:open-0002"]] {
            let (fixture, list) = (&fixture, &list);
            scope.spawn(move || {
                let started = Instant::now();
                let failed =
                    fixture.json_with_env(&[command, &["--exclude-file", list]].concat(), &env, 2);
                assert!(started.elapsed() >= Duration::from_millis(150), "{command:?}");
                assert_eq!(failed["data"], Value::Null, "{command:?}");
                let message = failed["diagnostics"][0]["message"].as_str().unwrap();
                assert_eq!(
                    message,
                    "excluded sessions could not be removed from the index because another slimetrail process is using it"
                );
            });
        }
    });
    assert_eq!(fixture.indexed(), [HIDDEN, SHOWN]);
}

#[test]
fn the_background_refresh_keeps_the_exclusions_of_its_search() {
    let fixture = Fixture::new();
    let list = fixture.list("list.json", &["claude:held-0001"], &[]);
    let found = fixture.json(&["search", "leakedword", "--exclude-file", &list], 0);
    assert_eq!(found["data"]["count"], 0);
    fixture.wait_for_worker();
    assert_eq!(fixture.indexed(), [SHOWN]);
    let index = fixture.at("index");
    assert!(Path::new(&index).join("search-refresh-queue.json").exists());
}

fn note(value: &Value) -> &str {
    assert_eq!(value["incomplete"], false);
    let diagnostics = value["diagnostics"].as_array().unwrap();
    let mut notes = diagnostics
        .iter()
        .filter(|diagnostic| diagnostic["code"] == "sessions_excluded");
    let note = notes.next().unwrap();
    assert!(notes.next().is_none(), "{value}");
    note["message"].as_str().unwrap()
}

const NOTHING: &str = "List entries that matched nothing in the stores this run looked at: ";

#[test]
fn every_command_that_enumerates_names_the_entries_that_matched_nothing() {
    let fixture = Fixture::new();
    let sessions = ["claude:held-0001", "claude:open-9999", "codex:open-0003"];
    let inside = fixture.at(".claude/projects/*/open-0002.jsonl");
    let inside = inside.to_str().unwrap();
    let unseen = fixture.at(".codex/sessions/gone.jsonl");
    let paths = ["/nowhere/one.jsonl", inside, unseen.to_str().unwrap()];
    let list = fixture.list("list.json", &sessions, &paths);
    let root = fs::canonicalize(fixture.temp.path()).unwrap();
    let inside = root.join(".claude/projects/*/open-0002.jsonl");
    let mut named = [
        "/nowhere/one.jsonl".to_owned(),
        inside.display().to_string(),
    ];
    named.sort();
    let named = named.join(", ");
    for command in [
        &["search", "words"][..],
        &["sessions"],
        &["timeline", "--since", "2026-01-01", "--until", "2026-01-02"],
        &["index"],
        &["search", "words"],
    ] {
        let found = fixture.json(&[command, &["--exclude-file", &list]].concat(), 0);
        let expected = format!(
            "Sessions or files on the exclusion list were left out. {NOTHING}{named}. List entries that matched nothing in those stores outside the folders left out: claude:open-9999"
        );
        assert_eq!(note(&found), expected, "{command:?}");
        fixture.wait_for_worker();
    }
    let read = fixture.json(&["read", "claude:open-0002", "--exclude-file", &list], 0);
    let message = note(&read);
    assert!(
        message.starts_with(&format!("{NOTHING}{named}. ")),
        "{message}"
    );
    assert!(message.ends_with(": claude:open-9999"), "{message}");
}

#[test]
fn an_entry_below_a_left_out_folder_is_not_called_unmatched() {
    let fixture = Fixture::new();
    let folder = fixture.at(".claude/projects/app-held-0001");
    let file = folder.join("held-0001.jsonl");
    let paths = [folder.to_str().unwrap(), file.to_str().unwrap()];
    let list = fixture.list("list.json", &[], &paths);
    let found = fixture.json(&["sessions", "--exclude-file", &list], 0);
    assert_eq!(
        note(&found),
        "Sessions or files on the exclusion list were left out"
    );
    let list = fixture.list("list.json", &["claude:other-0009"], &paths);
    let found = fixture.json(&["sessions", "--exclude-file", &list], 0);
    assert!(
        note(&found).ends_with(
            "matched nothing in those stores outside the folders left out: claude:other-0009"
        ),
        "{}",
        note(&found)
    );
}

#[test]
fn a_listed_session_is_refused_by_name_before_a_store_is_read() {
    let fixture = Fixture::new();
    let list = fixture.list("list.json", &["claude:held-0001"], &[]);
    for command in ["read", "entries", "tail"] {
        let command = [command, "claude:held-0001", "--exclude-file", &list];
        let refused = fixture.json(&command, 2);
        let message = refused["diagnostics"][0]["message"].as_str().unwrap();
        assert!(
            message.contains("session claude:held-0001 is on the exclusion list"),
            "{message}"
        );
    }
}

#[test]
fn a_config_file_that_was_named_must_exist() {
    let fixture = Fixture::new();
    let missing = fixture.at("missing.toml");
    let missing = missing.to_str().unwrap();
    let run = |config: Option<&str>, args: &[&str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_slimetrail"));
        command
            .env_clear()
            .env("HOME", fixture.temp.path())
            .env("TMPDIR", fixture.temp.path())
            .env("TZ", "UTC")
            .current_dir(fixture.temp.path())
            .args(["--agent", "claude", "--scope", "all"])
            .args(args);
        if let Some(config) = config {
            command.env("SLIMETRAIL_CONFIG", config);
        }
        command.output().unwrap()
    };
    let commands = [&["sessions"][..], &["index", "--coverage", "full"]];
    for command in commands {
        let failed = run(Some(missing), command);
        assert_eq!(failed.status.code(), Some(2), "{command:?}");
        let stderr = String::from_utf8(failed.stderr).unwrap();
        assert!(stderr.contains(missing), "{stderr}");
    }
    let config = fixture.at(".config/slimetrail/config.toml");
    fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(missing, &config).unwrap();
    for command in commands {
        let failed = run(None, command);
        assert_eq!(failed.status.code(), Some(2), "{command:?}");
        let stderr = String::from_utf8(failed.stderr).unwrap();
        assert!(stderr.contains(config.to_str().unwrap()), "{stderr}");
    }
    assert!(!Path::new(missing).exists());
    assert!(!fixture.at(".local").exists());
    fs::remove_file(&config).unwrap();
    assert_eq!(run(None, &["sessions"]).status.code(), Some(0));
}

fn snapshot_tree(root: &Path) -> std::collections::BTreeMap<PathBuf, (u32, Option<Vec<u8>>)> {
    use std::os::unix::fs::PermissionsExt;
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
fn forget_check_cli_reports_counts_only_and_never_writes_to_index_dir() {
    let fixture = Fixture::new();
    let list = fixture.list("list.json", &["claude:held-0001"], &[]);
    let root = fixture.temp.path().to_str().unwrap();

    let refused = fixture.json(&["forget", "--check"], 2);
    assert!(
        refused["diagnostics"][0]["message"]
            .as_str()
            .unwrap()
            .contains("--exclude-file")
    );
    let refused = fixture.json(
        &[
            "forget",
            "--check",
            "--exclude-file",
            &list,
            "--session",
            "claude:x",
        ],
        2,
    );
    assert!(
        refused["diagnostics"][0]["message"]
            .as_str()
            .unwrap()
            .contains("--session")
    );

    let clear = fixture.json(&["forget", "--check", "--exclude-file", &list], 0);
    assert_eq!(clear["incomplete"], false);
    assert_eq!(clear["diagnostics"], json!([]));
    assert_eq!(clear["data"], json!({"status": "clear", "sessions": 0}));
    assert!(!fixture.at("index").exists());

    fixture.json(&["index"], 0);
    let before = snapshot_tree(&fixture.at("index"));
    let output = fixture.run(&[
        "forget",
        "--check",
        "--exclude-file",
        &list,
        "--format",
        "json",
    ]);
    assert_eq!(output.status.code(), Some(0));
    assert!(
        output.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let holds: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(holds["incomplete"], false);
    assert_eq!(holds["diagnostics"], json!([]));
    assert_eq!(holds["data"], json!({"status": "holds", "sessions": 1}));
    let rendered = String::from_utf8(output.stdout).unwrap();
    for forbidden in [HIDDEN, SHOWN, "leakedword", "index-v", root] {
        assert!(!rendered.contains(forbidden), "{forbidden} in {rendered}");
    }
    assert_eq!(snapshot_tree(&fixture.at("index")), before);

    let absent = fixture.list("absent.json", &["claude:missing-9999"], &[]);
    let not_cleared = fixture.json(&["forget", "--check", "--exclude-file", &absent], 0);
    assert_eq!(not_cleared["incomplete"], false);
    assert_eq!(not_cleared["diagnostics"], json!([]));
    assert_eq!(
        not_cleared["data"],
        json!({"status": "not_checked", "sessions": null, "reason": "not_cleared"})
    );

    fixture.json(&["forget", "--exclude-file", &list], 0);
    let cleared = fixture.json(&["forget", "--check", "--exclude-file", &list], 0);
    assert_eq!(cleared["incomplete"], false);
    assert_eq!(cleared["diagnostics"], json!([]));
    assert_eq!(cleared["data"], json!({"status": "clear", "sessions": 0}));

    let old = fixture.write("index/index-v9.sqlite3", "old");
    fs::set_permissions(&old, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    let output = fixture.run(&[
        "forget",
        "--check",
        "--exclude-file",
        &list,
        "--format",
        "json",
    ]);
    assert_eq!(output.status.code(), Some(0));
    assert!(
        output.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let other: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(other["incomplete"], false);
    assert_eq!(other["diagnostics"], json!([]));
    assert_eq!(
        other["data"],
        json!({"status": "not_checked", "sessions": null, "reason": "other_index_versions"})
    );
    let rendered = String::from_utf8(output.stdout).unwrap();
    for forbidden in ["index-v9", root, HIDDEN] {
        assert!(!rendered.contains(forbidden), "{forbidden} in {rendered}");
    }
}

#[test]
fn a_listed_id_matches_in_either_case() {
    let fixture = Fixture::new();
    fixture.json(&["index"], 0);
    let list = fixture.list("list.json", &["claude:HELD-0001"], &[]);
    let forgotten = fixture.json(&["forget", "--exclude-file", &list], 0);
    assert_eq!(forgotten["data"]["removed"], 1);
    assert_eq!(forgotten["data"]["unmatched"], json!([]));
    assert_eq!(fixture.indexed(), [SHOWN]);
}

#[test]
fn deleting_a_listed_file_keeps_other_sessions_reusable() {
    let fixture = Fixture::new();
    let held = fixture.at(&format!(".claude/projects/app-{HIDDEN}/{HIDDEN}.jsonl"));
    let list = fixture.list("list.json", &[], &[held.to_str().unwrap()]);
    fixture.json(&["index", "--exclude-file", &list], 0);
    fs::remove_file(&held).unwrap();
    let again = fixture.json(&["index", "--exclude-file", &list], 0);
    assert_eq!(again["data"]["reparsed"], 0);
    assert_eq!(again["data"]["reused"], 1);
}

#[cfg(feature = "test-hooks")]
mod unfinished {
    use super::*;
    use slimetrail::index::DATABASE;
    use std::os::unix::process::ExitStatusExt;

    const LISTED: &[u8] = "\u{2E0E}".as_bytes();
    /// Starts with another byte than `LISTED`: the index stores only what differs from the term before.
    const DELETED: &[u8] = "\u{3B7C}".as_bytes();
    const SMALL_PARTS: (&str, &str) = ("SLIMETRAIL_TEST_MERGE_PAGES", "1");

    /// The checksums in the 136-byte header of a WAL index can equal a short marker by chance.
    fn contents(path: &Path) -> Vec<u8> {
        // A running worker can replace a file between the listing and this.
        let bytes = match fs::read(path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            bytes => bytes.unwrap(),
        };
        let header = if path.to_string_lossy().ends_with("-shm") {
            136
        } else {
            0
        };
        bytes.into_iter().skip(header).collect()
    }

    fn holding(fixture: &Fixture, needle: &[u8]) -> Vec<PathBuf> {
        let mut pending = vec![fixture.at("index")];
        let mut found = Vec::new();
        while let Some(path) = pending.pop() {
            if path.is_dir() {
                pending.extend(fs::read_dir(&path).unwrap().map(|e| e.unwrap().path()));
            } else if contents(&path)
                .windows(needle.len())
                .any(|bytes| bytes == needle)
            {
                found.push(path);
            }
        }
        found
    }

    fn words(seed: usize) -> String {
        (0..400).fold(String::new(), |text, n| {
            format!("{text} {:x}", (seed * 1000 + n).wrapping_mul(2_654_435_761))
        })
    }

    fn filled() -> (Fixture, PathBuf) {
        let fixture = Fixture::new();
        for n in 0..12 {
            fixture.session(&format!("more-{n}"), &words(n));
        }
        fixture.session(HIDDEN, &format!("leakedword \u{2E0E} {}", words(50)));
        let dropped = fixture.session("gone-0003", &format!("dropped \u{3B7C} {}", words(60)));
        fixture.json(&["index"], 0);
        assert_eq!(holding(&fixture, LISTED).len(), 1);
        (fixture, dropped)
    }

    fn untrusted(fixture: &Fixture) {
        Connection::open(fixture.at("index").join(DATABASE))
            .unwrap()
            .execute("DELETE FROM secure_writes", [])
            .unwrap();
    }

    fn cleared(fixture: &Fixture, list: &str) -> bool {
        let check = fixture.json(&["forget", "--check", "--exclude-file", list], 0);
        check["data"]["status"] == "clear"
    }

    fn recorded(fixture: &Fixture, entry: &str) -> bool {
        fs::read_to_string(fixture.at("index/exclusions.json"))
            .is_ok_and(|record| record.contains(entry))
    }

    fn killed(fixture: &Fixture, args: &[&str], stage: &str) -> bool {
        let status = fixture
            .command(args)
            .env("SLIMETRAIL_TEST_KILL_AT", stage)
            .env(SMALL_PARTS.0, SMALL_PARTS.1)
            .output()
            .unwrap()
            .status;
        status.signal() == Some(9)
    }

    #[test]
    fn a_run_killed_at_any_stage_is_not_taken_for_clean() {
        std::thread::scope(|scope| {
            for (stage, untrust) in [
                ("removed", false),
                ("merging", false),
                ("merging:5", false),
                ("merged", false),
                ("checked", false),
                ("cleaned", false),
                ("copied", true),
                ("cleaned", true),
            ] {
                scope.spawn(move || {
                    let (fixture, _) = filled();
                    if untrust {
                        untrusted(&fixture);
                    }
                    let list = fixture.list("list.json", &["claude:held-0001"], &[]);
                    let run = ["sessions", "--exclude-file", &list];
                    assert!(killed(&fixture, &run, stage), "{stage}");
                    assert!(!cleared(&fixture, &list), "{stage}");
                    assert!(!recorded(&fixture, "held-0001"), "{stage}");
                    fixture.sessions(&["--exclude-file", &list]);
                    assert!(cleared(&fixture, &list), "{stage}");
                    assert_eq!(holding(&fixture, LISTED), [] as [PathBuf; 0], "{stage}");
                });
            }
        });
    }

    #[test]
    fn a_drop_killed_at_any_stage_is_cleared_by_the_next_run() {
        std::thread::scope(|scope| {
            for stage in ["removed", "merging", "merging:5", "merged", "cleaned"] {
                scope.spawn(move || {
                    let (fixture, dropped) = filled();
                    let folder = fixture.at("elsewhere");
                    let list = fixture.list("list.json", &[], &[folder.to_str().unwrap()]);
                    fixture.sessions(&["--exclude-file", &list]);
                    fs::remove_file(dropped).unwrap();
                    let run = ["index", "--exclude-file", &list];
                    assert!(killed(&fixture, &run, stage), "{stage}");
                    assert!(!cleared(&fixture, &list), "{stage}");
                    assert!(!recorded(&fixture, "elsewhere"), "{stage}");
                    fixture.json(&["index", "--exclude-file", &list], 0);
                    assert!(cleared(&fixture, &list), "{stage}");
                    assert_eq!(holding(&fixture, DELETED), [] as [PathBuf; 0], "{stage}");
                });
            }
        });
    }

    #[test]
    fn runs_that_are_always_killed_still_reach_a_clean_index() {
        let (fixture, _) = filled();
        let list = fixture.list("list.json", &["claude:held-0001"], &[]);
        let run = ["sessions", "--exclude-file", &list];
        let mut attempts = 0;
        while killed(&fixture, &run, "merging:3") {
            attempts += 1;
            assert!(attempts < 500);
        }
        assert!(attempts > 3, "{attempts}");
        assert!(cleared(&fixture, &list));
        assert_eq!(holding(&fixture, LISTED), [] as [PathBuf; 0]);
    }

    #[test]
    fn a_query_out_of_time_names_the_command_and_leaves_the_rest_to_the_worker() {
        let (fixture, _) = filled();
        let list = fixture.list("list.json", &["claude:held-0001"], &[]);
        let query = ["search", "harmless", "--exclude-file", &list];
        let env = [("SLIMETRAIL_TEST_QUERY_LIMIT_MS", "0"), SMALL_PARTS];
        let failed = fixture.json_with_env(&query, &env, 2);
        assert_eq!(codes(&failed), ["fatal"]);
        assert_eq!(
            failed["diagnostics"][0]["message"],
            "text of excluded or deleted sessions is not yet fully cleared from the index; the work done so far is kept, run `slimetrail index` with the same exclusion list to finish it"
        );
        fixture.wait_for_worker();
        assert!(cleared(&fixture, &list));
        assert_eq!(holding(&fixture, LISTED), [] as [PathBuf; 0]);
        assert_eq!(fixture.json(&query, 0)["data"]["count"], 1);
    }

    #[test]
    fn a_narrow_and_a_wide_list_taking_turns_share_the_work() {
        let (fixture, dropped) = filled();
        fs::remove_file(dropped).unwrap();
        let narrow = fixture.list("narrow.json", &["claude:held-0001"], &[]);
        let wide = fixture.list("wide.json", &["claude:held-0001", "claude:gone-0003"], &[]);
        let mut attempts = 0;
        loop {
            let running = [&narrow, &wide].map(|list| {
                fixture
                    .command(&["sessions", "--exclude-file", list])
                    .env("SLIMETRAIL_TEST_KILL_AT", "merging:3")
                    .env(SMALL_PARTS.0, SMALL_PARTS.1)
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn()
                    .unwrap()
            });
            let ended = running.map(|mut child| child.wait().unwrap());
            if ended.iter().all(std::process::ExitStatus::success) {
                break;
            }
            for status in ended {
                assert!(status.success() || status.signal() == Some(9), "{status}");
            }
            attempts += 1;
            assert!(attempts < 500);
        }
        for list in [&narrow, &wide] {
            let check = fixture.json(&["forget", "--check", "--exclude-file", list], 0);
            assert_eq!(check["data"], json!({"status": "clear", "sessions": 0}));
        }
        for needle in [LISTED, DELETED] {
            assert_eq!(holding(&fixture, needle), [] as [PathBuf; 0]);
        }
    }

    #[test]
    fn an_older_build_that_stops_half_way_makes_the_next_run_copy_the_index() {
        use std::os::unix::fs::MetadataExt;
        let (fixture, _) = filled();
        let list = fixture.list("list.json", &["claude:other-0004"], &[]);
        fixture.sessions(&["--exclude-file", &list]);
        let database = fixture.at("index").join(DATABASE);
        let inode = || fs::metadata(&database).unwrap().ino();
        let before = inode();
        let update = |mode: &str| {
            let connection = Connection::open(&database).unwrap();
            connection
                .execute_batch(&format!(
                    "PRAGMA secure_delete={mode}; UPDATE refresh_runs SET diagnostics=diagnostics;"
                ))
                .unwrap();
        };
        let grown = fixture.list(
            "grown.json",
            &["claude:other-0004", "claude:other-0005"],
            &[],
        );
        update("ON");
        fixture.sessions(&["--exclude-file", &grown]);
        assert_eq!(inode(), before);
        let grown = fixture.list(
            "more.json",
            &["claude:other-0004", "claude:other-0006"],
            &[],
        );
        update("FAST");
        fixture.sessions(&["--exclude-file", &grown]);
        assert_ne!(inode(), before);
    }

    #[test]
    fn a_killed_run_takes_back_what_another_list_relied_on() {
        for stage in ["removed", "merging:2"] {
            let (fixture, _) = filled();
            let folder = fixture.at("quarantine");
            let folder = folder.to_str().unwrap();
            let paths = fixture.list("paths.json", &[], &[folder]);
            fixture.sessions(&["--exclude-file", &paths]);
            assert!(cleared(&fixture, &paths));
            fs::create_dir(fixture.at("quarantine")).unwrap();
            fs::rename(
                fixture.at(&format!(".claude/projects/app-{HIDDEN}/{HIDDEN}.jsonl")),
                fixture.at("quarantine/moved.jsonl"),
            )
            .unwrap();
            let both = fixture.list("both.json", &["claude:held-0001"], &[folder]);
            let run = ["sessions", "--exclude-file", &both];
            assert!(killed(&fixture, &run, stage), "{stage}");
            assert!(!recorded(&fixture, "quarantine"), "{stage}");
            fixture.sessions(&["--exclude-file", &paths]);
            assert!(cleared(&fixture, &paths), "{stage}");
            assert_eq!(holding(&fixture, LISTED), [] as [PathBuf; 0], "{stage}");
        }
    }

    #[test]
    fn the_worker_finishes_what_a_killed_query_began_on_a_large_index() {
        let (fixture, _) = filled();
        let list = fixture.list("list.json", &["claude:held-0001"], &[]);
        let status = fixture
            .command(&["sessions", "--exclude-file", &list])
            .env("SLIMETRAIL_TEST_LARGE_INDEX", "0")
            .env("SLIMETRAIL_TEST_KILL_AT", "merging:1")
            .env("SLIMETRAIL_TEST_KILL_PPID", std::process::id().to_string())
            .env(SMALL_PARTS.0, SMALL_PARTS.1)
            .output()
            .unwrap()
            .status;
        assert_eq!(status.signal(), Some(9));
        fixture.wait_for_worker();
        assert!(cleared(&fixture, &list));
        assert_eq!(holding(&fixture, LISTED), [] as [PathBuf; 0]);
    }

    #[test]
    fn tail_out_of_time_starts_no_worker() {
        let (fixture, _) = filled();
        let list = fixture.list("list.json", &["claude:held-0001"], &[]);
        let status = fixture
            .command(&["tail", "claude:open-0002", "--exclude-file", &list])
            .env("SLIMETRAIL_TEST_QUERY_LIMIT_MS", "0")
            .output()
            .unwrap()
            .status;
        assert_eq!(status.code(), Some(2));
        assert!(!fixture.at("index/search-refresh-queue.json").exists());
    }

    #[test]
    fn an_index_without_the_guard_is_trusted_only_with_a_record() {
        use std::os::unix::fs::MetadataExt;
        for known in [true, false] {
            let (fixture, _) = filled();
            let list = fixture.list("list.json", &["claude:other-0004"], &[]);
            fixture.sessions(&["--exclude-file", &list]);
            let database = fixture.at("index").join(DATABASE);
            Connection::open(&database)
                .unwrap()
                .execute_batch("DROP TRIGGER secure_writes_guard")
                .unwrap();
            if !known {
                fs::remove_file(fixture.at("index/exclusions.json")).unwrap();
            }
            let before = fs::metadata(&database).unwrap().ino();
            let grown = fixture.list(
                "grown.json",
                &["claude:other-0004", "claude:other-0005"],
                &[],
            );
            fixture.sessions(&["--exclude-file", &grown]);
            let kept = fs::metadata(&database).unwrap().ino() == before;
            assert_eq!(kept, known);
        }
    }

    const CLEARING: &str = "index_clearing";
    const COMMANDS: [&[&str]; 11] = [
        &["search", "dropped"],
        &["search", "dropped", "--count"],
        &["search", "drop+ed", "--regex"],
        &["search", "dropped", "--sort", "recent"],
        &["search", "\u{3B7C}"],
        &["search", "words", "--not", "dropped"],
        &["sessions"],
        &["timeline", "--since", "2026-08-01", "--until", "2026-08-31"],
        &["read", "claude:open-0002"],
        &["entries", "claude:open-0002"],
        &["tail", "claude:open-0002"],
    ];

    fn notes_clearing(answer: &Value) -> bool {
        codes(answer).contains(&CLEARING)
    }

    /// The worker that the query starts cannot finish before the query has answered.
    fn beside_a_held_worker(fixture: &Fixture, query: &[&str]) -> Value {
        let gate = fixture.write("gate", "");
        let hold = format!("merged:{}", gate.to_str().unwrap());
        let answer = fixture.json_with_env(query, &[("SLIMETRAIL_TEST_HOLD_AT", &hold)], 0);
        fs::remove_file(gate).unwrap();
        answer
    }

    fn wait_for(path: &Path) {
        let started = Instant::now();
        while !path.exists() {
            assert!(started.elapsed() < Duration::from_secs(20));
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    struct Held {
        fixture: Fixture,
        list: String,
        folder: PathBuf,
        gate: PathBuf,
    }

    impl Held {
        /// A refresh has dropped a session, and the worker stands still at `stage` of the clearing.
        fn at(stage: &str, moved: bool) -> Self {
            let (fixture, dropped) = filled();
            let folder = fixture.at(".claude/projects/quarantine");
            fs::create_dir(&folder).unwrap();
            let list = fixture.list("list.json", &[], &[folder.to_str().unwrap()]);
            fixture.json(&["index", "--exclude-file", &list], 0);
            if moved {
                fs::rename(dropped, folder.join("moved.jsonl")).unwrap();
            } else {
                fs::remove_file(dropped).unwrap();
            }
            let gate = fixture.write("gate", "");
            let held = Self {
                fixture,
                list,
                folder,
                gate,
            };
            let noticed = held.query_with(&["sessions"], &[held.hold(stage)], 0);
            assert!(notes_clearing(&noticed));
            assert_eq!(noticed["data"]["count"], 14);
            wait_for(&held.fixture.at("gate.held"));
            held
        }

        fn hold(&self, stage: &str) -> (String, String) {
            let gate = self.gate.to_str().unwrap();
            ("SLIMETRAIL_TEST_HOLD_AT".into(), format!("{stage}:{gate}"))
        }

        fn query_with(&self, args: &[&str], env: &[(String, String)], code: i32) -> Value {
            let args = [args, &["--exclude-file", &self.list]].concat();
            let env: Vec<_> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
            let env = [env.as_slice(), &[SMALL_PARTS]].concat();
            self.fixture.json_with_env(&args, &env, code)
        }

        fn query(&self, args: &[&str], code: i32) -> Value {
            self.query_with(args, &[], code)
        }

        fn status(&self) -> Value {
            let check = ["forget", "--check", "--exclude-file", &self.list];
            self.fixture.json(&check, 0)["data"]["status"].clone()
        }

        fn finish(&self) {
            fs::remove_file(&self.gate).unwrap();
            self.fixture.wait_for_worker();
            assert_eq!(self.status(), "clear");
            assert_eq!(holding(&self.fixture, DELETED), [] as [PathBuf; 0]);
        }
    }

    #[test]
    fn no_command_shows_remains_of_a_dropped_session_while_it_is_cleared() {
        std::thread::scope(|scope| {
            for (stage, moved) in [
                ("merging", false),
                ("merging", true),
                ("merged", false),
                ("merged", true),
            ] {
                scope.spawn(move || {
                    let held = Held::at(stage, moved);
                    if stage != "merged" {
                        assert_ne!(holding(&held.fixture, DELETED), [] as [PathBuf; 0]);
                    }
                    for command in COMMANDS {
                        let answer = held.query(command, 0);
                        assert!(notes_clearing(&answer), "{stage} {command:?}");
                        assert_eq!(answer["incomplete"], false, "{stage} {command:?}");
                        let data = answer["data"].to_string();
                        for remains in ["gone-0003", "dropped \u{3B7C}"] {
                            assert!(!data.contains(remains), "{stage} {command:?}: {data}");
                        }
                    }
                    let found =
                        |word: &str| held.query(&["search", word], 0)["data"]["count"].clone();
                    assert_eq!((found("dropped"), found("harmless")), (json!(0), json!(1)));
                    for command in ["read", "entries", "tail"] {
                        let refused = held.query(&[command, "claude:gone-0003"], 2);
                        let message = refused["diagnostics"][0]["message"].as_str().unwrap();
                        assert!(
                            message.starts_with("invalid argument: session not found"),
                            "{message}"
                        );
                    }
                    assert_eq!(held.status(), "not_checked");
                    held.finish();
                    assert!(!notes_clearing(&held.query(&["sessions"], 0)));
                });
            }
        });
    }

    #[test]
    fn answers_while_a_drop_is_cleared_are_those_given_afterwards() {
        let held = Held::at("merging", false);
        fs::remove_dir_all(held.fixture.at(".claude/projects/app-more-3")).unwrap();
        let grown = held
            .fixture
            .at(&format!(".claude/projects/app-{SHOWN}/{SHOWN}.jsonl"));
        let later = json!({"type":"user","sessionId":SHOWN,"uuid":"u2","cwd":"/fixture/project","timestamp":"2026-08-10T10:02:00Z","message":{"role":"user","content":"more"}});
        let text = fs::read_to_string(&grown).unwrap();
        fs::write(&grown, format!("{text}{later}\n")).unwrap();
        held.fixture.session("late-0004", "late words");
        let queries: [&[&str]; 3] = [
            &["sessions"],
            &["timeline", "--since", "2026-08-01", "--until", "2026-08-31"],
            &["search", "words", "--sort", "recent"],
        ];
        let answers = || queries.map(|query| held.query(query, 0)["data"].clone());
        let meanwhile = answers();
        held.finish();
        let indexed = held.fixture.indexed();
        assert!(indexed.contains(&"late-0004".into()));
        assert!(!indexed.contains(&"more-3".into()));
        assert_eq!(meanwhile, answers());
    }

    #[test]
    fn a_file_that_moves_away_while_a_drop_is_cleared_is_withheld() {
        use std::os::unix::fs::PermissionsExt;
        let held = Held::at("merging", false);
        let fixture = &held.fixture;
        let closed = fixture.at(".claude/projects/app-more-1");
        fs::rename(
            fixture.at(&format!(".claude/projects/app-{SHOWN}/{SHOWN}.jsonl")),
            held.folder.join("later.jsonl"),
        )
        .unwrap();
        fs::set_permissions(&closed, fs::Permissions::from_mode(0o000)).unwrap();
        let search = held.query(&["search", "harmless"], 1);
        let sessions = held.query(&["sessions"], 1);
        let read = held.query(&["read", "claude:open-0002"], 1);
        fs::set_permissions(&closed, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(search["data"]["count"], 0);
        assert_eq!(sessions["data"]["count"], 12);
        assert!(codes(&sessions).contains(&"incomplete_inventory"));
        assert_eq!(read["data"], Value::Null);
        held.finish();
    }

    #[test]
    fn a_store_that_is_gone_while_a_drop_is_cleared_answers_as_afterwards() {
        let held = Held::at("merging", false);
        let store = held.fixture.at(".claude/projects");
        let away = held.fixture.at("away");
        fs::rename(&store, &away).unwrap();
        let meanwhile = held.query(&["sessions"], 0);
        assert_eq!(meanwhile["data"]["count"], 0);
        held.finish();
        assert_eq!(meanwhile["data"], held.query(&["sessions"], 0)["data"]);
    }

    #[test]
    fn agents_above_the_build_limit_keep_their_last_state_while_a_drop_is_cleared() {
        let held = Held::at("merging", false);
        held.fixture.session("late-0004", "late words");
        let limited = held.query_with(
            &["sessions"],
            &[("SLIMETRAIL_TEST_BUILD_LIMIT_MS".into(), "0".into())],
            1,
        );
        assert_eq!(limited["data"]["count"], 14);
        assert!(codes(&limited).contains(&"index_required"));
        assert_eq!(held.query(&["sessions"], 0)["data"]["count"], 15);
        held.finish();
    }

    #[test]
    fn a_file_that_moves_away_is_withheld_for_agents_above_the_build_limit() {
        let held = Held::at("merging", false);
        fs::rename(
            held.fixture
                .at(&format!(".claude/projects/app-{SHOWN}/{SHOWN}.jsonl")),
            held.folder.join("later.jsonl"),
        )
        .unwrap();
        held.fixture.session("late-0004", "late words");
        let limited = held.query_with(
            &["sessions"],
            &[("SLIMETRAIL_TEST_BUILD_LIMIT_MS".into(), "0".into())],
            1,
        );
        assert_eq!(limited["data"]["count"], 13);
        assert!(!limited["data"].to_string().contains(SHOWN));
        assert!(codes(&limited).contains(&"incomplete_inventory"));
        held.finish();
    }

    #[test]
    fn a_new_entry_waits_for_a_drop_that_is_being_cleared() {
        let limit = [("SLIMETRAIL_TEST_QUERY_LIMIT_MS", "300")];
        for (name, sessions) in [
            ("matches", "claude:held-0001"),
            ("matches-nothing", "claude:other-0009"),
        ] {
            let held = Held::at("merging", false);
            let grown =
                held.fixture
                    .list("grown.json", &[sessions], &[held.folder.to_str().unwrap()]);
            for command in COMMANDS {
                let args = [command, &["--exclude-file", &grown]].concat();
                let failed = held.fixture.json_with_env(&args, &limit, 2);
                assert_eq!(codes(&failed), ["fatal"], "{name} {command:?}");
            }
            fs::remove_file(&held.gate).unwrap();
            let query = ["sessions", "--exclude-file", &grown];
            assert!(!notes_clearing(&held.fixture.json(&query, 0)), "{name}");
            assert!(recorded(&held.fixture, &sessions[7..]), "{name}");
            held.fixture.wait_for_worker();
            // The worker read beside the last write, which then leaves its log to the next one.
            held.fixture.json(&query, 0);
            assert!(cleared(&held.fixture, &grown), "{name}");
        }
    }

    #[test]
    fn a_listed_session_indexed_while_a_query_opens_makes_it_wait() {
        let held = Held::at("merging", false);
        let listed = held.fixture.session("listed-0009", "leakedword \u{2E0E}");
        fs::rename(listed, held.folder.join("listed.jsonl")).unwrap();
        let gate = held.fixture.write("open", "");
        let stage = format!("ensured:{}", gate.to_str().unwrap());
        let mut query = held
            .fixture
            .command(&["sessions", "--exclude-file", &held.list])
            .env("SLIMETRAIL_TEST_HOLD_AT", stage)
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        wait_for(&held.fixture.at("open.held"));
        held.finish();
        held.fixture.json(&["index"], 0);
        assert_eq!(held.status(), "holds");
        fs::remove_file(gate).unwrap();
        assert!(query.wait().unwrap().success());
        assert_eq!(held.status(), "clear");
    }

    #[test]
    fn a_worker_killed_at_any_stage_is_replaced_by_the_next_query() {
        std::thread::scope(|scope| {
            for stage in ["removed", "merging", "merging:5", "merged", "cleaned"] {
                scope.spawn(move || {
                    let (fixture, dropped) = filled();
                    let list = fixture.list(
                        "list.json",
                        &[],
                        &[fixture.at("elsewhere").to_str().unwrap()],
                    );
                    let query = ["search", "dropped", "--exclude-file", &list];
                    fixture.json(&["index", "--exclude-file", &list], 0);
                    fs::remove_file(dropped).unwrap();
                    let kill = [("SLIMETRAIL_TEST_KILL_AT", stage), SMALL_PARTS];
                    let sessions = ["sessions", "--exclude-file", &list];
                    let noticed = fixture.json_with_env(&sessions, &kill, 0);
                    assert!(notes_clearing(&noticed), "{stage}");
                    fixture.wait_for_worker();
                    assert!(!cleared(&fixture, &list), "{stage}");
                    let next = beside_a_held_worker(&fixture, &query);
                    assert!(notes_clearing(&next), "{stage}");
                    assert_eq!(next["data"]["count"], 0, "{stage}");
                    fixture.wait_for_worker();
                    assert!(cleared(&fixture, &list), "{stage}");
                    assert_eq!(holding(&fixture, DELETED), [] as [PathBuf; 0], "{stage}");
                });
            }
        });
    }

    #[test]
    fn a_query_that_gets_no_worker_clears_the_index_itself() {
        let (fixture, dropped) = filled();
        let list = fixture.list(
            "list.json",
            &[],
            &[fixture.at("elsewhere").to_str().unwrap()],
        );
        fixture.json(&["index", "--exclude-file", &list], 0);
        fs::remove_file(dropped).unwrap();
        let queue = fixture.write("index/search-refresh-queue.lock", "");
        fs::set_permissions(&queue, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
        let busy = File::open(queue).unwrap();
        busy.lock().unwrap();
        let answer = fixture.json(&["sessions", "--exclude-file", &list], 0);
        assert!(!notes_clearing(&answer));
        assert!(cleared(&fixture, &list));
    }

    #[test]
    fn a_query_shows_the_error_that_stopped_the_worker() {
        let (fixture, dropped) = filled();
        let list = fixture.list(
            "list.json",
            &[],
            &[fixture.at("elsewhere").to_str().unwrap()],
        );
        let query = ["sessions", "--exclude-file", &list];
        fixture.json(&["index", "--exclude-file", &list], 0);
        Connection::open(fixture.at("index").join(DATABASE))
            .unwrap()
            .execute(
                "INSERT INTO search_fts(rowid,folded) VALUES(999999,'ab')",
                [],
            )
            .unwrap();
        fs::remove_file(dropped).unwrap();
        assert!(notes_clearing(&fixture.json(&query, 0)));
        fixture.wait_for_worker();
        let failed = fixture.json(&query, 2);
        assert_eq!(
            failed["diagnostics"][0]["message"],
            "text of deleted sessions could not be removed from the index; delete the index directory and run `slimetrail index`"
        );
    }

    #[test]
    fn a_drop_killed_before_it_is_proven_makes_the_next_query_wait() {
        for stage in ["withdrawn", "dropped"] {
            let (fixture, dropped) = filled();
            let folder = fixture.at("elsewhere");
            let list = fixture.list("list.json", &[], &[folder.to_str().unwrap()]);
            let query = ["sessions", "--exclude-file", &list];
            fixture.json(&["index", "--exclude-file", &list], 0);
            fs::remove_file(dropped).unwrap();
            assert!(killed(&fixture, &query, stage), "{stage}");
            assert!(!cleared(&fixture, &list), "{stage}");
            // Before the commit the row is still there, so only then is there something to merge.
            if stage == "dropped" {
                let limit = [("SLIMETRAIL_TEST_QUERY_LIMIT_MS", "0")];
                let failed = fixture.json_with_env(&query, &limit, 2);
                let message = failed["diagnostics"][0]["message"].as_str().unwrap();
                assert!(message.contains("not yet fully cleared"), "{message}");
            }
            fixture.json(&query, 0);
            fixture.wait_for_worker();
            assert!(cleared(&fixture, &list), "{stage}");
            assert_eq!(holding(&fixture, DELETED), [] as [PathBuf; 0], "{stage}");
        }
    }

    #[test]
    fn workers_that_always_die_leave_the_clearing_to_a_query() {
        let (fixture, dropped) = filled();
        let folder = fixture.at("elsewhere");
        let list = fixture.list("list.json", &[], &[folder.to_str().unwrap()]);
        let query = ["sessions", "--exclude-file", &list];
        fixture.json(&["index", "--exclude-file", &list], 0);
        fs::remove_file(dropped).unwrap();
        let dies = [("SLIMETRAIL_TEST_KILL_AT", "removed")];
        for _ in 0..3 {
            assert!(notes_clearing(&fixture.json_with_env(&query, &dies, 0)));
            fixture.wait_for_worker();
            assert!(!cleared(&fixture, &list));
        }
        assert!(killed(&fixture, &query, "removed"));
        assert!(!notes_clearing(&fixture.json(&query, 0)));
        assert!(cleared(&fixture, &list));
        fs::remove_dir_all(fixture.at(".claude/projects/app-more-3")).unwrap();
        assert!(notes_clearing(&beside_a_held_worker(&fixture, &query)));
        fixture.wait_for_worker();
    }

    #[test]
    fn a_query_killed_before_it_asks_for_a_worker_leaves_a_proof() {
        let (fixture, dropped) = filled();
        let folder = fixture.at("elsewhere");
        let list = fixture.list("list.json", &[], &[folder.to_str().unwrap()]);
        let query = ["sessions", "--exclude-file", &list];
        fixture.json(&["index", "--exclude-file", &list], 0);
        fs::remove_file(dropped).unwrap();
        assert!(killed(&fixture, &query, "saved"));
        assert!(!cleared(&fixture, &list));
        let next = beside_a_held_worker(&fixture, &query);
        assert!(notes_clearing(&next));
        fixture.wait_for_worker();
        assert!(cleared(&fixture, &list));
    }

    #[test]
    fn a_refresh_without_the_list_keeps_the_proof_of_a_drop() {
        let (fixture, dropped) = filled();
        let folder = fixture.at("elsewhere");
        let list = fixture.list("list.json", &[], &[folder.to_str().unwrap()]);
        let query = ["sessions", "--exclude-file", &list];
        fixture.json(&["index", "--exclude-file", &list], 0);
        fs::remove_file(dropped).unwrap();
        let dies = [("SLIMETRAIL_TEST_KILL_AT", "removed")];
        fixture.json_with_env(&query, &dies, 0);
        fixture.wait_for_worker();
        fixture.session("late-0004", "late words");
        fixture.json(&["index"], 0);
        let answer = beside_a_held_worker(&fixture, &query);
        assert!(notes_clearing(&answer));
        fixture.wait_for_worker();
        assert!(cleared(&fixture, &list));
    }

    #[test]
    fn a_listed_session_indexed_meanwhile_ends_the_leave_to_answer() {
        let (fixture, dropped) = filled();
        let hidden = fixture.at(&format!(".claude/projects/app-{HIDDEN}"));
        let list = fixture.list("list.json", &[], &[hidden.to_str().unwrap()]);
        let query = ["sessions", "--exclude-file", &list];
        fixture.json(&["index", "--exclude-file", &list], 0);
        fs::remove_file(dropped).unwrap();
        let kill = [("SLIMETRAIL_TEST_KILL_AT", "merging"), SMALL_PARTS];
        assert!(notes_clearing(&fixture.json_with_env(&query, &kill, 0)));
        fixture.wait_for_worker();
        fixture.json(&["index"], 0);
        assert!(fixture.indexed().contains(&HIDDEN.into()));
        fs::remove_dir_all(&hidden).unwrap();
        fixture.json(&["index"], 0);
        let answer = fixture.json(&query, 0);
        assert!(!notes_clearing(&answer), "{answer}");
        assert!(cleared(&fixture, &list));
        assert_eq!(holding(&fixture, LISTED), [] as [PathBuf; 0]);
    }
}
