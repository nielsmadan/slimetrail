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
