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
        let record = json!({"type":"user","sessionId":id,"uuid":"u1","cwd":"/fixture/project","message":{"role":"user","content":text}});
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

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_slimetrail"))
            .env_clear()
            .env("HOME", self.temp.path())
            .env("XDG_DATA_HOME", self.at("data"))
            .env("TMPDIR", self.temp.path())
            .env("TZ", "UTC")
            .current_dir(self.temp.path())
            .args(["--index-dir", self.at("index").to_str().unwrap()])
            .args(["--agent", "claude", "--scope", "all"])
            .args(args)
            .output()
            .unwrap()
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
        let lease = File::open(self.at("index/search-refresh.lock")).unwrap();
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
    let sessions = ["claude:held-0001", "claude:HELD-0001", "pi:open-0002"];
    let list = fixture.list("list.json", &sessions, &["/nowhere/one.jsonl"]);
    let forgotten = fixture.json(&["forget", "--exclude-file", &list], 0);
    let backup = fs::canonicalize(backup).unwrap();
    assert_eq!(
        forgotten["data"],
        json!({
            "removed": 2,
            "indexes_removed": 0,
            "unmatched": ["claude:HELD-0001", "/nowhere/one.jsonl"],
            "unrecognized_files": [backup],
        })
    );
    assert!(backup.exists());
}

#[test]
fn a_busy_index_stops_the_run_with_an_error() {
    let fixture = Fixture::new();
    fixture.json(&["index"], 0);
    let list = fixture.list("list.json", &["claude:held-0001"], &[]);
    let reader = File::open(fixture.at("index/lifecycle.lock")).unwrap();
    reader.lock_shared().unwrap();
    std::thread::scope(|scope| {
        for command in [&["search", "words"][..], &["tail", "claude:open-0002"]] {
            let (fixture, list) = (&fixture, &list);
            scope.spawn(move || {
                let failed = fixture.json(&[command, &["--exclude-file", list]].concat(), 2);
                assert_eq!(failed["data"], Value::Null, "{command:?}");
                let message = failed["diagnostics"][0]["message"].as_str().unwrap();
                assert!(message.contains("excluded sessions could not be removed"));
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
