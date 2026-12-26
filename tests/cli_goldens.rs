#[path = "cli_goldens/corpus.rs"]
mod corpus;

use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};
use tempfile::TempDir;

const TIMELINE: &[&str] = &["timeline", "--since", "2026-08-10", "--until", "2026-08-11"];

const SESSIONS: &[&str] = &[
    "antigravity:agy-main",
    "claude:claude-canonical",
    "claude:worker",
    "codex:codex-canonical",
    "codex:root-thread",
    "cursor:cursor-main",
    "devin:devin-main",
    "droid:droid-canonical",
    "opencode:opencode-main",
    "pi:pi-canonical",
];

struct Fixture(TempDir);

impl Fixture {
    fn new() -> Self {
        let fixture = Self(tempfile::tempdir().unwrap());
        corpus::write(fixture.root(), "config.toml", "coverage = \"compact\"\n");
        corpus::populate(fixture.root());
        fixture
    }

    fn root(&self) -> &Path {
        self.0.path()
    }

    fn run(&self, args: &[&str], code: i32) -> Value {
        let mut command = Command::new(env!("CARGO_BIN_EXE_slimetrail"));
        command
            .env_clear()
            .current_dir(self.root())
            .env("TZ", "UTC");
        for (variable, path) in [
            ("HOME", ""),
            ("TMPDIR", ""),
            ("XDG_CONFIG_HOME", "config"),
            ("XDG_DATA_HOME", "data"),
            ("SLIMETRAIL_CONFIG", "config.toml"),
            ("ANTIGRAVITY_DATA_DIR", "antigravity"),
            ("CLAUDE_CONFIG_DIR", "claude"),
            ("SESSION_TRACKER_PROJECTS_DIR", "claude/projects"),
            ("CODEX_HOME", "codex"),
            ("CODEX_SESSIONS_DIR", "codex/sessions"),
            ("CURSOR_DATA_DIR", "cursor"),
            ("CURSOR_CONFIG_DIR", "cursor-config"),
            ("DEVIN_SESSIONS_DIR", "devin"),
            ("FACTORY_HOME_OVERRIDE", ""),
            ("OPENCODE_DB", corpus::OPENCODE),
            ("PI_CODING_AGENT_DIR", "pi"),
            ("PI_CODING_AGENT_SESSION_DIR", "pi/sessions"),
            ("PI_SESSIONS_DIR", "pi/sessions"),
        ] {
            command.env(variable, self.root().join(path));
        }
        let output = command
            .args(["--format", "json", "--scope", "all", "--time-zone", "UTC"])
            .arg("--index-dir")
            .arg(self.root().join("index"))
            .args(args)
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(code),
            "{args:?}\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let mut actual: Value = serde_json::from_slice(&output.stdout).unwrap();
        if args[0] == "index" {
            assert!(actual["data"]["elapsed_ms"].is_u64(), "{actual}");
            actual["data"]["elapsed_ms"] = json!(0);
        }
        let mut normalized = actual.to_string();
        for path in [self.root().canonicalize().unwrap().as_path(), self.root()] {
            let encoded = json!(path).to_string();
            normalized = normalized.replace(&encoded[1..encoded.len() - 1], "/fixture/store");
        }
        serde_json::from_str(&normalized).unwrap()
    }
}

fn golden(name: &str, mut actual: Value) {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/cli-goldens")
        .join(format!("{name}.json"));
    actual.sort_all_objects();
    let actual = format!("{}\n", serde_json::to_string_pretty(&actual).unwrap());
    let expected = fs::read_to_string(&path).unwrap();
    if expected != actual {
        let line = expected
            .lines()
            .zip(actual.lines())
            .take_while(|(expected, actual)| expected == actual)
            .count();
        let wanted = expected.lines().nth(line).unwrap_or("<end of file>");
        let received = actual.lines().nth(line).unwrap_or("<end of file>");
        panic!(
            "{}:{}\nexpected: {wanted}\n  actual: {received}\n\nActual JSON:\n{actual}",
            path.display(),
            line + 1
        );
    }
}

#[test]
fn inventory_search_and_timeline() {
    let fixture = Fixture::new();
    golden(
        "inventory",
        json!({
            "cold_index": fixture.run(&["index"], 0),
            "warm_index": fixture.run(&["index"], 0),
            "sessions": fixture.run(&["sessions"], 0),
            "search": fixture.run(&["search", "-e", "needle", "-e", "café", "--with-locations"], 0),
            "timeline": fixture.run(TIMELINE, 1),
        }),
    );
}

fn session_output(fixture: &Fixture, session: &str) -> Value {
    json!({
        "read": fixture.run(&["read", session, "--mode", "full"], 0),
        "entries": fixture.run(&["entries", session], 0),
        "tail": fixture.run(&["tail", session, "--entries", "2"], 0),
    })
}

#[test]
fn read_entries_and_tail() {
    let fixture = Fixture::new();
    for session in SESSIONS {
        let name = session.replace(':', "-");
        golden(&name, session_output(&fixture, session));
    }
}

#[test]
fn append_resumes_a_torn_record() {
    let fixture = Fixture::new();
    fixture.run(&["index"], 0);
    corpus::append_claude(
        fixture.root(),
        br#"{"type":"user","uuid":"append","timestamp":"2026-08-10T10:27:00Z","message":{"content":"new needle"#,
        1,
    );
    let torn_index = fixture.run(&["index"], 1);
    let search = &["search", "new needle"];
    let before = fixture.run(search, 1);
    let torn_entries = fixture.run(&["entries", "claude:claude-canonical"], 1);
    corpus::append_claude(fixture.root(), b" completed\"}}\n", 2);
    golden(
        "append",
        json!({
            "torn_index": torn_index,
            "torn_entries": torn_entries,
            "before_search": before,
            "append_index": fixture.run(&["index"], 0),
            "after_search": fixture.run(search, 0),
            "after_tail": fixture.run(&["tail", "claude:claude-canonical", "--entries", "2"], 0),
        }),
    );
}

#[test]
fn broken_source_reports_incomplete_results() {
    let fixture = Fixture::new();
    corpus::write(
        fixture.root(),
        corpus::OPENCODE,
        "synthetic invalid SQLite database",
    );
    golden(
        "broken",
        json!({
            "index": fixture.run(&["index"], 1),
            "sessions": fixture.run(&["sessions"], 1),
            "search": fixture.run(&["search", "needle", "--agent", "claude,opencode"], 1),
        }),
    );
}

#[test]
fn excluded_session_disappears_from_an_existing_index() {
    let fixture = Fixture::new();
    fixture.run(&["index"], 0);
    let search = &["search", "excludedphrase"];
    let before = fixture.run(search, 0);
    let excluded = json!({"version": 1, "sessions": ["claude:held"], "paths": [fixture.root().join(corpus::HELD)]});
    corpus::write(fixture.root(), "excluded.json", excluded.to_string());
    let list_path = fixture.root().join("excluded.json");
    let list = [
        "--agent",
        "claude",
        "--exclude-file",
        list_path.to_str().unwrap(),
    ];
    golden(
        "excluded",
        json!({
            "before_search": before,
            "index": fixture.run(&[&["index"][..], &list].concat(), 0),
            "sessions": fixture.run(&[&["sessions"][..], &list].concat(), 0),
            "search": fixture.run(&[search.as_slice(), &list].concat(), 0),
            "timeline": fixture.run(&[TIMELINE, &list].concat(), 0),
            "read": fixture.run(&[&["read", "claude:held"][..], &list].concat(), 2),
        }),
    );
}

#[test]
fn native_database_conversation_and_shared_database_children() {
    let fixture = Fixture::new();
    corpus::add_native_database_sessions(fixture.root());
    let agents = ["--agent", "antigravity,devin,opencode"];
    golden(
        "database-sessions",
        json!({
            "index": fixture.run(&[&["index"][..], &agents].concat(), 0),
            "sessions": fixture.run(&[&["sessions"][..], &agents].concat(), 0),
            "search": fixture.run(&[&["search", "dbcase", "--with-locations"][..], &agents].concat(), 0),
            "timeline": fixture.run(&[TIMELINE, &agents].concat(), 0),
        }),
    );
    for (name, session) in [
        ("antigravity-agy-native", "antigravity:agy-native"),
        ("devin-helper", "devin:devin-main/helper"),
        ("opencode-child", "opencode:opencode-child"),
    ] {
        golden(name, session_output(&fixture, session));
    }
}

#[test]
fn exclusion_applies_to_sessions_inside_shared_databases() {
    let fixture = Fixture::new();
    corpus::add_native_database_sessions(fixture.root());
    let agents = ["--agent", "devin,opencode"];
    fixture.run(&[&["index"][..], &agents].concat(), 0);
    let search = &["search", "-e", "dbcase", "-e", "needle"];
    let before = fixture.run(&[search.as_slice(), &agents].concat(), 0);
    let excluded = json!({
        "version": 1,
        "sessions": ["devin:devin-main/helper", "opencode:opencode-child"],
        "paths": []
    });
    corpus::write(fixture.root(), "excluded.json", excluded.to_string());
    let path = fixture.root().join("excluded.json");
    let list = ["--exclude-file", path.to_str().unwrap()];
    golden(
        "database-excluded",
        json!({
            "before_search": before,
            "index": fixture.run(&[&["index"][..], &agents, &list].concat(), 0),
            "sessions": fixture.run(&[&["sessions"][..], &agents, &list].concat(), 0),
            "search": fixture.run(&[search.as_slice(), &agents, &list].concat(), 0),
            "read_devin": fixture.run(&[&["read", "devin:devin-main/helper"][..], &list].concat(), 2),
            "read_opencode": fixture.run(&[&["read", "opencode:opencode-child"][..], &list].concat(), 2),
        }),
    );
}

#[test]
fn archive_only_transcript_and_live_duplicate() {
    let fixture = Fixture::new();
    corpus::add_archive(fixture.root());
    let selection = [
        "--session",
        "claude:claude-archived,claude:claude-canonical",
    ];
    golden(
        "archive",
        json!({
            "sessions": fixture.run(&[&["sessions"][..], &selection].concat(), 0),
            "search": fixture.run(&[&["search", "-e", "archivecase", "-e", "Please find the needle"][..], &selection].concat(), 0),
            "archived": session_output(&fixture, "claude:claude-archived"),
            "duplicate_resolution": fixture.run(&["entries", "claude:claude-canonical"], 0),
        }),
    );
}

#[test]
fn derived_titles_and_prompts_from_wrapper_first_records() {
    let fixture = Fixture::new();
    corpus::add_wrapper_first_sessions(fixture.root());
    let selection = ["--session", "claude:reminder-first,codex:environment-first"];
    golden(
        "wrapper-first",
        json!({
            "sessions": fixture.run(&[&["sessions"][..], &selection].concat(), 0),
            "search": fixture.run(&[&["search", "wrappercase", "--with-locations"][..], &selection].concat(), 0),
            "timeline": fixture.run(&[TIMELINE, &selection].concat(), 0),
            "claude": session_output(&fixture, "claude:reminder-first"),
            "codex": session_output(&fixture, "codex:environment-first"),
        }),
    );
}
