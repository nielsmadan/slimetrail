#[allow(dead_code)]
mod support;
use rusqlite::Connection;
use serde_json::{Value, json};
use std::{
    fs,
    path::Path,
    process::{Command, Output, Stdio},
    time::{Duration, Instant},
};
use tempfile::TempDir;

struct Fixture {
    temp: TempDir,
}
impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        fs::create_dir_all(temp.path().join("codex/sessions")).unwrap();
        Self { temp }
    }
    fn root(&self) -> &Path {
        self.temp.path()
    }
    fn write_opencode(&self) {
        let path = self.root().join("data/opencode/opencode.db");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let store = Connection::open(path).unwrap();
        store
            .execute_batch(include_str!("fixtures/opencode-schema.sql"))
            .unwrap();
        support::opencode_session(&store, "main", "opencode needle");
    }

    fn write(&self, text: &str) {
        let records = [
            json!({"type":"session_meta","payload":{"id":"sample","cwd":self.root().join("work/app"),"git":{"branch":"main"}}}),
            json!({"type":"response_item","timestamp":"2026-10-25T00:30:00Z","payload":{"type":"message","role":"user","content":text}}),
            json!({"type":"response_item","timestamp":"2026-10-25T00:40:00Z","payload":{"type":"message","role":"assistant","content":"Second reply"}}),
        ];
        fs::write(
            self.root().join("codex/sessions/sample.jsonl"),
            records
                .iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n")
                + "\n",
        )
        .unwrap();
    }
    fn command(&self) -> Command {
        self.command_for_index(&self.root().join("index"))
    }
    fn command_for_index(&self, index: &Path) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_slimetrail"));
        command
            .env_clear()
            .env("HOME", self.root())
            .env("CODEX_HOME", self.root().join("codex"))
            .env("XDG_DATA_HOME", self.root().join("data"))
            .env("TZ", "UTC")
            .arg("--index-dir")
            .arg(index);
        command
    }
    fn run(&self, args: &[&str]) -> Output {
        self.command().args(args).output().unwrap()
    }
    fn json(&self, args: &[&str], code: i32) -> Value {
        let output = self
            .command()
            .args(["--format", "json"])
            .args(args)
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(code),
            "stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(value["version"], 1);
        value
    }
    fn occurrences(&self, args: &[&str]) -> u64 {
        let value = self.json(
            &[&["search"], args, &["--agent=codex", "--scope", "all"]].concat(),
            0,
        );
        value["data"]["results"][0]["matches"].as_u64().unwrap_or(0)
    }
}

#[test]
fn search_complete_empty_partial_and_fatal_envelopes() {
    let fixture = Fixture::new();
    fixture.write("Unicode café 🐌 and a.b");
    let complete = fixture.json(
        &["search", "A.B", "-i", "--agent=codex", "--scope", "all"],
        0,
    );
    assert_eq!(complete["incomplete"], false);
    assert_eq!(complete["diagnostics"].as_array().unwrap().len(), 1);
    assert_eq!(complete["diagnostics"][0]["code"], "search_coverage");
    assert_eq!(complete["data"]["count"], 1);
    assert_eq!(complete["data"]["results"][0]["ref"], "codex:sample");
    assert_eq!(
        complete["data"]["results"][0]["first_ts"],
        "2026-10-25T00:30:00Z"
    );
    let empty = fixture.json(&["search", "missing", "--agent=codex", "--scope", "all"], 0);
    assert_eq!(empty["data"]["results"], json!([]));
    let partial = fixture.json(
        &[
            "search",
            "café",
            "--agent=codex",
            "--agent=claude",
            "--scope",
            "all",
        ],
        1,
    );
    assert_eq!(partial["incomplete"], true);
    assert_eq!(partial["data"]["count"], 1);
    assert_ne!(
        partial["diagnostics"].as_array().unwrap().as_slice(),
        &[] as &[Value]
    );
    let unavailable = fixture.json(&["search", "x", "--agent=claude", "--scope", "all"], 1);
    assert_eq!(unavailable["data"]["results"], json!([]));
    let fatal = fixture.json(&["search", "(", "--regex", "--agent=codex"], 2);
    assert_eq!(fatal["data"], Value::Null);
    assert_eq!(fatal["diagnostics"][0]["code"], "fatal");
    let absent = fixture.json(&["read", "codex:absent"], 2);
    assert_eq!(absent["data"], Value::Null);
    let unavailable_read = fixture.json(&["read", "claude:absent"], 1);
    assert_eq!(unavailable_read["data"], Value::Null);
    let unavailable_entries = fixture.json(&["entries", "claude:absent"], 1);
    assert_eq!(unavailable_entries["data"]["entries"], json!([]));
    assert_eq!(unavailable_entries["data"]["session"], Value::Null);
}

#[test]
fn read_pages_concatenate_unicode_and_entries_finalize_metadata() {
    let fixture = Fixture::new();
    fixture.write("café 🐌 needle");
    let full = fixture.json(&["read", "codex:sample"], 0);
    let body = full["data"]["body"].as_str().unwrap();
    let mut actual = String::new();
    let mut offset = 0;
    loop {
        let page = fixture.json(
            &[
                "read",
                "codex:sample",
                "--max-chars",
                "7",
                "--offset",
                &offset.to_string(),
            ],
            0,
        );
        let data = &page["data"];
        let text = data["body"].as_str().unwrap();
        assert_eq!(data["returned_chars"], text.chars().count());
        actual.push_str(text);
        match data["next_offset"].as_u64() {
            Some(next) => offset = next,
            None => break,
        }
    }
    assert_eq!(actual, body);
    let entries = fixture.json(&["entries", "codex:sample"], 0);
    assert_eq!(entries["data"]["entries"][0]["text"], "café 🐌 needle");
    assert_eq!(
        entries["data"]["entries"][0]["timestamp_ms"],
        1_792_888_200_000_i64
    );
    assert_eq!(entries["data"]["session"]["ref"], "codex:sample");
    assert_eq!(entries["incomplete"], false);
    let raw = fixture.run(&["entries", "codex:sample", "--format", "json"]);
    let raw = String::from_utf8(raw.stdout).unwrap();
    assert!(raw.find("\"entries\"").unwrap() < raw.find("\"session\"").unwrap());
}

#[test]
fn text_read_reports_scalar_continuation_without_changing_transcript() {
    let fixture = Fixture::new();
    fixture.write("café 🐌 needle");
    let full = fixture.json(&["read", "codex:sample"], 0);
    let body = full["data"]["body"].as_str().unwrap();
    let split = body.chars().position(|ch| ch == '🐌').unwrap() + 1;
    let first = fixture.run(&["read", "codex:sample", "--max-chars", &split.to_string()]);
    assert!(first.status.success());
    assert_eq!(
        String::from_utf8(first.stdout).unwrap(),
        body.chars().take(split).collect::<String>()
    );
    assert_eq!(
        String::from_utf8(first.stderr).unwrap(),
        format!("Transcript truncated; continue with --offset {split}\n")
    );
    let last = fixture.run(&["read", "codex:sample", "--offset", &split.to_string()]);
    assert!(last.status.success());
    assert_eq!(
        String::from_utf8(last.stdout).unwrap(),
        body.chars().skip(split).collect::<String>()
    );
    assert_eq!(last.stderr, b"");
}

#[test]
fn incremental_index_reports_reuse_and_change() {
    let fixture = Fixture::new();
    fixture.write("needle");
    let first = fixture.json(&["index", "--agent=codex"], 0);
    assert_eq!(first["data"]["reparsed"], 1);
    let repeated = fixture.json(&["index", "--agent=codex"], 0);
    assert_eq!(repeated["data"]["reparsed"], 0);
    assert_eq!(repeated["data"]["reused"], 1);
    fixture.write("changed needle text");
    let changed = fixture.json(&["index", "--agent=codex"], 0);
    assert_eq!(changed["data"]["reparsed"], 1);
}

#[test]
fn help_selection_scope_and_environment_are_honored() {
    let fixture = Fixture::new();
    fixture.write("needle");
    let help = fixture.run(&["--help"]);
    assert!(help.status.success());
    let text = String::from_utf8(help.stdout).unwrap();
    for command in ["search", "read", "timeline", "index", "sessions", "entries"] {
        let row = text
            .lines()
            .find(|line| line.trim_start().starts_with(&format!("{command} ")))
            .unwrap();
        assert!(
            !row.trim_start()
                .strip_prefix(command)
                .unwrap()
                .trim()
                .is_empty(),
            "{row}"
        );
    }
    let mut command = fixture.command();
    let output = command
        .env("AGENT_HARNESS", "codex")
        .args([
            "sessions",
            "--agent=current",
            "--scope",
            "all",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap()["data"]["count"],
        1
    );
    let target = fixture.root().join("work/app");
    let current = fixture.json(
        &[
            "sessions",
            "--agent=codex",
            "--scope",
            "current",
            "--cwd",
            target.to_str().unwrap(),
        ],
        0,
    );
    assert_eq!(current["data"]["count"], 1);
    let expanded = fixture.json(
        &[
            "sessions",
            "--agent=codex",
            "--scope",
            "current",
            "--cwd",
            "~/work/app",
        ],
        0,
    );
    assert_eq!(expanded["data"]["count"], 1);
    let sibling = fixture.root().join("work/other");
    let siblings = fixture.json(
        &[
            "sessions",
            "--agent=codex",
            "--cwd",
            sibling.to_str().unwrap(),
        ],
        0,
    );
    assert_eq!(siblings["data"]["count"], 1);
    let mismatch = fixture.json(
        &[
            "sessions",
            "--agent=codex",
            "--scope",
            "current",
            "--cwd",
            sibling.to_str().unwrap(),
        ],
        0,
    );
    assert_eq!(mismatch["data"]["count"], 0);
    let default_all = fixture.json(&["sessions", "--scope", "all"], 1);
    assert_eq!(default_all["data"]["count"], 1);
}

#[test]
fn agent_current_rejects_a_missing_or_unknown_harness() {
    let fixture = Fixture::new();
    fixture.write("needle");
    let invalid = fixture.json(&["sessions", "--agent=current"], 2);
    assert!(
        invalid["diagnostics"][0]["message"]
            .as_str()
            .unwrap()
            .contains("--agent current requires AGENT_HARNESS")
    );
    let output = fixture
        .command()
        .env("AGENT_HARNESS", "vim")
        .args(["--format", "json", "sessions", "--agent=current"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    let unknown: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(unknown["data"], Value::Null);
    assert!(
        unknown["diagnostics"][0]["message"]
            .as_str()
            .unwrap()
            .contains(
                "AGENT_HARNESS must name one of claude, codex, cursor, devin, droid, opencode, pi"
            )
    );

    let config = fixture.root().join("config.toml");
    let existing = "# Search preference\ncoverage = \"compact\"\n";
    fs::write(&config, existing).unwrap();
    let output = fixture
        .command()
        .env("AGENT_HARNESS", "vim")
        .env("SLIMETRAIL_CONFIG", &config)
        .args([
            "index",
            "--agent=current",
            "--coverage",
            "full",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(fs::read_to_string(&config).unwrap(), existing);
    assert!(!fixture.root().join("index").exists());
}

#[test]
fn agent_selectors_are_additive_and_all_takes_precedence() {
    let fixture = Fixture::new();
    fixture.write("needle");
    let projects = fixture.root().join(".claude/projects/app");
    fs::create_dir_all(&projects).unwrap();
    fs::write(
        projects.join("claude.jsonl"),
        json!({"type":"user","sessionId":"claude-sample","uuid":"u1","cwd":fixture.root().join("work/app"),"message":{"content":"needle"}}).to_string() + "\n",
    ).unwrap();
    let output = fixture
        .command()
        .env("AGENT_HARNESS", "CoDeX")
        .args([
            "search",
            "needle",
            "--agent=current",
            "--agent=claude",
            "--scope",
            "all",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let selected: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(selected["data"]["agents"], json!(["claude", "codex"]));
    assert_eq!(
        selected["data"]["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|hit| hit["ref"].as_str().unwrap())
            .collect::<std::collections::BTreeSet<_>>(),
        std::collections::BTreeSet::from(["claude:claude-sample", "codex:sample"])
    );
    let all = fixture.json(
        &[
            "search",
            "needle",
            "--agent=all",
            "--agent=codex",
            "--scope",
            "all",
        ],
        1,
    );
    assert_eq!(
        all["data"]["agents"],
        json!([
            "claude", "codex", "cursor", "devin", "droid", "opencode", "pi",
        ])
    );
    assert_eq!(all["data"]["count"], 2);
    let invalid = fixture.json(&["sessions", "--agent=all", "--agent=current"], 2);
    assert_eq!(invalid["data"], Value::Null);
    assert!(
        invalid["diagnostics"][0]["message"]
            .as_str()
            .unwrap()
            .contains("AGENT_HARNESS")
    );
    let output = fixture
        .command()
        .env("AGENT_HARNESS", "CoDeX")
        .args([
            "search",
            "needle",
            "--agent=all",
            "--agent=current",
            "--scope",
            "all",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let selected: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(selected["data"]["agents"], all["data"]["agents"]);
    assert_eq!(selected["data"]["count"], 2);
    let listed = fixture.json(
        &[
            "search",
            "needle",
            "--agent",
            "claude,codex",
            "--scope",
            "all",
        ],
        0,
    );
    assert_eq!(listed["data"]["agents"], json!(["claude", "codex"]));
    assert_eq!(listed["data"]["count"], 2);
}

fn siblings_hint(result: &Value) -> Option<String> {
    result["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["code"] == "siblings_scope")
        .map(|d| d["message"].as_str().unwrap().to_owned())
}

#[test]
fn empty_siblings_results_point_to_scope_all() {
    let fixture = Fixture::new();
    fixture.write("needle");
    let at = |cwd: &str, args: &[&str]| {
        let cwd = fixture.root().join(cwd);
        fixture.json(
            &[args, &["--agent=codex", "--cwd", cwd.to_str().unwrap()][..]].concat(),
            0,
        )
    };
    let elsewhere = format!(
        "Only sessions started directly under {} were included; pass `--scope all` to include every directory",
        fixture.root().join("elsewhere").display()
    );
    let missed = at("elsewhere/dir", &["search", "needle"]);
    assert_eq!(missed["data"]["count"], 0);
    assert_eq!(siblings_hint(&missed).unwrap(), elsewhere);
    let listed = at("elsewhere/dir", &["sessions"]);
    assert_eq!(listed["data"]["count"], 0);
    assert_eq!(siblings_hint(&listed).unwrap(), elsewhere);
    let timeline = at("elsewhere/dir", &["timeline", "--days", "3650"]);
    assert_eq!(timeline["data"]["sessions"], json!([]));
    assert_eq!(siblings_hint(&timeline).unwrap(), elsewhere);
    let empty_app = at("elsewhere/dir", &["search", "needle", "--app", ""]);
    assert_eq!(siblings_hint(&empty_app).unwrap(), elsewhere);
    assert_eq!(
        siblings_hint(&at("/", &["search", "needle"])).unwrap(),
        "Only sessions started in / were included; pass `--scope all` to include every directory"
    );
    let sibling = at("work/other", &["search", "needle"]);
    assert_eq!(sibling["data"]["count"], 1);
    assert_eq!(siblings_hint(&sibling), None);
    for args in [
        &["search", "needle", "--scope", "current"][..],
        &["search", "needle", "--app", "elsewhere"],
        &[
            "search",
            "needle",
            "--session",
            "codex:sample",
            "--branch",
            "other",
        ],
    ] {
        let result = at("elsewhere/dir", args);
        assert_eq!(result["data"]["count"], 0, "{args:?}");
        assert_eq!(siblings_hint(&result), None, "{args:?}");
    }
    let text = fixture
        .command()
        .args(["search", "needle", "--agent=codex", "--cwd"])
        .arg(fixture.root().join("elsewhere/dir"))
        .output()
        .unwrap();
    assert_eq!(text.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&text.stdout), "No matches.\n");
    assert!(
        String::from_utf8_lossy(&text.stderr).contains(&format!("siblings_scope: {elsewhere}\n"))
    );
}

#[test]
fn replaced_agent_flags_name_their_replacement() {
    let fixture = Fixture::new();
    fixture.write("--codex");
    for (flag, replacement) in [
        ("--codex", "'--codex' was replaced by '--agent codex'"),
        (
            "--all",
            "'--all' was replaced by '--agent all'; to include every directory, use '--scope all'",
        ),
        ("--current", "'--current' was replaced by '--agent current'"),
    ] {
        let output = fixture.run(&["search", "needle", flag]);
        assert_eq!(output.status.code(), Some(2), "{flag}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(replacement),
            "{flag}"
        );
    }
    let literal = fixture.json(
        &["search", "--agent=codex", "--scope", "all", "--", "--codex"],
        0,
    );
    assert_eq!(literal["data"]["count"], 1);
    let help = fixture.run(&["search", "--help", "--codex"]);
    assert_eq!(help.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&help.stdout).contains("Usage: slimetrail search"));
}

#[test]
fn opencode_selectors_current_and_exact_refs_are_accepted() {
    let fixture = Fixture::new();
    fixture.write_opencode();
    let sessions = fixture.json(&["sessions", "--agent", "opencode", "--scope", "all"], 0);
    assert_eq!(sessions["data"]["sessions"][0]["ref"], "opencode:main");
    let read = fixture.json(&["read", "opencode:main"], 0);
    assert_eq!(read["data"]["ref"], "opencode:main");
    assert!(
        read["data"]["body"]
            .as_str()
            .unwrap()
            .contains("opencode needle")
    );
    let entries = fixture.json(&["entries", "opencode:main"], 0);
    assert_eq!(entries["data"]["entries"][0]["text"], "opencode needle");
    let current = fixture
        .command()
        .env("AGENT_HARNESS", "opencode")
        .args(["--format", "json", "index", "--agent=current"])
        .output()
        .unwrap();
    assert_eq!(
        current.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&current.stderr)
    );
    let envelope: Value = serde_json::from_slice(&current.stdout).unwrap();
    assert_eq!(envelope["incomplete"], false);
    assert_eq!(envelope["data"]["discovered"], 1);
    assert_eq!(
        envelope["data"]["reused"].as_u64().unwrap()
            + envelope["data"]["reparsed"].as_u64().unwrap(),
        1
    );
}

#[test]
fn literal_regex_case_and_kind_options_reach_api() {
    let fixture = Fixture::new();
    fixture.write("a.b NEEDLE");
    let literal = fixture.json(&["search", "a.b", "--agent=codex", "--scope", "all"], 0);
    assert_eq!(literal["data"]["count"], 1);
    let sensitive = fixture.json(
        &[
            "search",
            "needle",
            "--case-sensitive",
            "--agent=codex",
            "--scope",
            "all",
        ],
        0,
    );
    assert_eq!(sensitive["data"]["count"], 0);
    let regex = fixture.json(
        &[
            "search",
            "a.b|reply",
            "--regex",
            "--agent=codex",
            "--scope",
            "all",
        ],
        0,
    );
    assert_eq!(regex["data"]["results"][0]["matches"], 2);
    let tools = fixture.json(
        &[
            "search",
            "a.b",
            "--kind",
            "tool",
            "--agent=codex",
            "--scope",
            "all",
        ],
        0,
    );
    assert_eq!(tools["data"]["count"], 0);
}

#[test]
fn case_flags_follow_smart_case_and_last_flag_wins() {
    let fixture = Fixture::new();
    fixture.write("a.b NEEDLE Needle");
    for (args, expected) in [
        (&["needle"][..], 2),
        (&["Needle"], 1),
        (&["-s", "needle"], 0),
        (&["--case-sensitive", "needle"], 0),
        (&["--case-sensitive", "NEEDLE"], 1),
        (&["-i", "Needle"], 2),
        (&["--ignore-case", "Needle"], 2),
        (&["-s", "-i", "Needle"], 2),
        (&["-i", "-s", "Needle"], 1),
        (&["-i", "-S", "Needle"], 1),
        (&["-i", "--smart-case", "needle"], 2),
        (&["-s", "-S", "needle"], 2),
        (&["-S", "-s", "needle"], 0),
        (&["-ii", "Needle"], 2),
        (&["-isS", "Needle"], 1),
    ] {
        assert_eq!(fixture.occurrences(args), expected, "{args:?}");
    }
}

#[test]
fn regex_queries_use_smart_case_end_to_end() {
    let fixture = Fixture::new();
    fixture.write("a.b NEEDLE Needle");
    for (args, expected) in [
        (&["--regex", "Needle|zzz"][..], 1),
        (&["--regex", "needle|zzz"], 2),
        (&["--regex", r"\Wneedle"], 2),
        (&["-E", "needle|zzz"], 2),
        (&["-i", "--regex", "(?-i)Needle"], 1),
    ] {
        assert_eq!(fixture.occurrences(args), expected, "{args:?}");
    }
}

#[test]
fn fixed_strings_and_regex_last_wins() {
    let fixture = Fixture::new();
    fixture.write("axb");
    assert_eq!(fixture.occurrences(&["--regex", "-F", "a.b"]), 0);
    assert_eq!(
        fixture.occurrences(&["--regex", "--fixed-strings", "a.b"]),
        0
    );
    assert_eq!(fixture.occurrences(&["-F", "--regex", "a.b"]), 1);
}

#[test]
fn word_flag_reaches_api() {
    let fixture = Fixture::new();
    fixture.write("trust rust_ rust Rust");
    for (args, expected) in [
        (&["rust"][..], 4),
        (&["-w", "rust"], 2),
        (&["--word-regexp", "rust"], 2),
        (&["-w", "Rust"], 1),
        (&["-w", "-s", "rust"], 1),
        (&["-w", "-i", "Rust"], 2),
    ] {
        assert_eq!(fixture.occurrences(args), expected, "{args:?}");
    }
}

#[test]
fn word_query_starting_with_dash_follows_double_dash() {
    let fixture = Fixture::new();
    fixture.write("a -foo b x-foo");
    let value = fixture.json(
        &[
            "search",
            "--agent=codex",
            "--scope",
            "all",
            "-w",
            "--",
            "-foo",
        ],
        0,
    );
    assert_eq!(value["data"]["results"][0]["matches"], 1);
}

#[test]
fn refs_only_with_json_is_invalid_argument() {
    let fixture = Fixture::new();
    fixture.write("needle");
    for flag in ["-l", "--refs-only"] {
        let value = fixture.json(
            &["search", "needle", flag, "--agent=codex", "--scope", "all"],
            2,
        );
        assert_eq!(value["data"], Value::Null);
        assert_eq!(value["incomplete"], true);
        assert_eq!(value["diagnostics"][0]["code"], "fatal");
        assert_eq!(
            value["diagnostics"][0]["message"],
            "invalid argument: --refs-only applies to text output; JSON results already include ref"
        );
    }
}

#[test]
fn timeline_parses_zones_inclusive_dates_and_rejects_dst_ambiguities() {
    let fixture = Fixture::new();
    fixture.write("needle");
    let timeline = fixture.json(
        &[
            "timeline",
            "--since",
            "2026-10-25",
            "--until",
            "2026-10-25",
            "--time-zone",
            "Europe/Berlin",
            "--agent=codex",
            "--scope",
            "all",
        ],
        0,
    );
    assert_eq!(timeline["data"]["sessions"][0]["active_minutes"], 10.0);
    assert_eq!(timeline["data"]["daily_active_minutes"]["2026-10-25"], 10.0);
    for time in ["2026-10-25T02:30:00", "2026-03-29T02:30:00"] {
        let result = fixture.json(
            &[
                "timeline",
                "--since",
                time,
                "--until",
                "2026-10-26",
                "--time-zone",
                "Europe/Berlin",
                "--agent=codex",
            ],
            2,
        );
        assert!(
            result["diagnostics"][0]["message"]
                .as_str()
                .unwrap()
                .contains("explicit UTC offset")
        );
    }
    let explicit = fixture.json(
        &[
            "timeline",
            "--since",
            "2026-10-25T02:00:00+02:00",
            "--until",
            "2026-10-25T03:00:00+01:00",
            "--time-zone",
            "Europe/Berlin",
            "--agent=codex",
            "--scope",
            "all",
        ],
        0,
    );
    assert_eq!(explicit["data"]["sessions"].as_array().unwrap().len(), 1);
    for args in [
        vec!["timeline"],
        vec!["timeline", "--days", "0"],
        vec!["timeline", "--days", "-1"],
        vec!["timeline", "--since", "2026-10-25", "--days", "1"],
        vec![
            "timeline",
            "--since",
            "2026-10-25",
            "--time-zone",
            "invalid/zone",
        ],
    ] {
        assert_eq!(fixture.run(&args).status.code(), Some(2));
    }
    let duration = fixture.json(
        &[
            "timeline",
            "--days",
            "1",
            "--until",
            "2026-10-25T01:00:00Z",
            "--agent=codex",
            "--scope",
            "all",
        ],
        0,
    );
    assert_eq!(duration["data"]["sessions"].as_array().unwrap().len(), 1);
    let mut command = fixture.command();
    let output = command
        .env("TZ", "Invalid/Zone")
        .args(["sessions", "--agent=codex", "--time-zone", "UTC"])
        .output()
        .unwrap();
    assert!(output.status.success());
}

#[test]
fn fatal_index_errors_are_json_and_stderr_without_transcript() {
    let fixture = Fixture::new();
    fixture.write("private synthetic marker");
    fs::write(fixture.root().join("index"), "blocking file").unwrap();
    let output = fixture
        .command()
        .args(["sessions", "--agent=codex", "--format", "json"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["data"], Value::Null);
    assert_eq!(value["incomplete"], true);
    assert_eq!(
        value["diagnostics"][0]["message"],
        "invalid argument: index directories must be private directories with mode 0700"
    );
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        "fatal: invalid argument: index directories must be private directories with mode 0700\n"
    );
    assert!(
        !String::from_utf8(output.stdout)
            .unwrap()
            .contains("private synthetic marker")
    );
}

#[test]
fn post_read_timestamp_errors_keep_private_text_out_of_diagnostics() {
    let fixture = Fixture::new();
    fixture.write("private synthetic marker");
    fixture.json(&["index", "--agent=codex"], 0);
    let db = rusqlite::Connection::open(
        fixture
            .root()
            .join("index")
            .join(slimetrail::index::DATABASE),
    )
    .unwrap();
    db.execute(
        "UPDATE entries SET timestamp=?1,timestamp_raw=NULL WHERE entry_index=0",
        [i64::MAX],
    )
    .unwrap();
    drop(db);
    for format in ["json", "text"] {
        let output = fixture.run(&["read", "codex:sample", "--format", format]);
        assert_eq!(output.status.code(), Some(2));
        assert_eq!(
            String::from_utf8(output.stderr).unwrap(),
            "fatal: invalid timestamp\n"
        );
        if format == "json" {
            let value: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(value["data"], Value::Null);
            assert_eq!(value["diagnostics"][0]["message"], "invalid timestamp");
        }
        assert!(
            !String::from_utf8(output.stdout)
                .unwrap()
                .contains("private synthetic marker")
        );
    }
}

#[test]
fn broken_stdout_is_quiet() {
    let fixture = Fixture::new();
    fixture.write(&"needle".repeat(100_000));
    let mut child = fixture
        .command()
        .args(["entries", "codex:sample", "--format", "json"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    assert_eq!(output.stderr, b"");
}

#[test]
fn default_index_uses_xdg_data_home_and_explicit_index_wins() {
    let fixture = Fixture::new();
    fixture.write("needle");
    let output = Command::new(env!("CARGO_BIN_EXE_slimetrail"))
        .env_clear()
        .env("HOME", fixture.root())
        .env("CODEX_HOME", fixture.root().join("codex"))
        .env("XDG_DATA_HOME", fixture.root().join("data"))
        .env("TZ", "UTC")
        .args(["index", "--agent=codex"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(fixture.root().join("data/slimetrail").is_dir());
    fixture.json(&["index", "--agent=codex"], 0);
    assert!(fixture.root().join("index").is_dir());
}

#[test]
fn entries_keep_partial_records_and_report_final_status() {
    use std::io::Write;
    let fixture = Fixture::new();
    fixture.write("good record");
    let mut file = fs::OpenOptions::new()
        .append(true)
        .open(fixture.root().join("codex/sessions/sample.jsonl"))
        .unwrap();
    writeln!(file, "{{malformed").unwrap();
    let output = fixture.json(&["entries", "codex:sample"], 1);
    assert_eq!(output["data"]["entries"][0]["text"], "good record");
    assert_eq!(output["data"]["session"]["ref"], "codex:sample");
    assert_eq!(output["incomplete"], true);
    assert_ne!(
        output["diagnostics"].as_array().unwrap().as_slice(),
        &[] as &[Value]
    );
}

#[test]
fn unavailable_unselected_root_allows_healthy_selection_and_identifies_partial_source() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = Fixture::new();
    let blocked = fixture.root().join("blocked");
    fs::create_dir(&blocked).unwrap();
    let pi = fixture.root().join("pi");
    fs::create_dir(&pi).unwrap();
    fs::write(pi.join("one.jsonl"), "{\"type\":\"session\",\"id\":\"healthy\"}\n{\"type\":\"message\",\"message\":{\"role\":\"user\",\"content\":\"usable needle\"}}\n").unwrap();
    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o000)).unwrap();
    let run = |mixed| {
        let mut command = fixture.command();
        command
            .env("SESSION_TRACKER_PROJECTS_DIR", blocked.join("projects"))
            .env("PI_SESSIONS_DIR", &pi)
            .args([
                "search",
                "needle",
                "--agent=pi",
                "--scope",
                "all",
                "--format",
                "json",
            ]);
        if mixed {
            command.arg("--agent=claude");
        }
        command.output().unwrap()
    };
    let single = run(false);
    let mixed = run(true);
    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(
        single.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&single.stderr)
    );
    assert_eq!(mixed.status.code(), Some(1));
    for output in [&single, &mixed] {
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(value["data"]["results"][0]["ref"], "pi:healthy");
    }
    assert_eq!(
        String::from_utf8(mixed.stderr).unwrap(),
        format!(
            "source_unavailable: [claude {}] Required session store could not be enumerated\n{}",
            blocked.join("projects").display(),
            String::from_utf8(single.stderr).unwrap()
        )
    );
}

#[test]
fn malformed_source_stderr_has_identity_and_preserves_text_read_stdout() {
    let fixture = Fixture::new();
    fixture.write("usable needle");
    let complete = fixture.run(&["read", "codex:sample"]);
    let path = fixture.root().join("codex/sessions/sample.jsonl");
    let valid = fs::read_to_string(&path).unwrap();
    fs::write(&path, valid + "private malformed marker\n").unwrap();
    let partial = fixture.run(&["read", "codex:sample"]);
    assert_eq!(partial.status.code(), Some(1));
    assert_eq!(partial.stdout, complete.stdout);
    assert_eq!(
        String::from_utf8(partial.stderr).unwrap(),
        format!(
            "malformed_records: [codex {}] 1 nonempty records were not valid JSON objects\n",
            path.display()
        )
    );
}

fn tool_session(fixture: &Fixture) {
    let output = format!("early-literal {} late-literal", "x".repeat(10_000));
    let records = [
        json!({"type":"session_meta","payload":{"id":"tool","cwd":fixture.root().join("work/app")}}),
        json!({"type":"response_item","timestamp":"2026-10-25T00:30:00Z","payload":{"type":"function_call_output","call_id":"c1","output":output}}),
        json!({"type":"response_item","timestamp":"2026-10-25T00:31:00Z","payload":{"type":"reasoning","summary":[{"type":"summary_text","text":"pondered riddle"}]}}),
    ];
    fs::write(
        fixture.root().join("codex/sessions/tool.jsonl"),
        records
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n",
    )
    .unwrap();
}

fn index_settings(fixture: &Fixture) -> (String, Option<String>) {
    let db = rusqlite::Connection::open(
        fixture
            .root()
            .join("index")
            .join(slimetrail::index::DATABASE),
    )
    .unwrap();
    db.query_row("SELECT coverage,coverage_pending FROM settings", [], |r| {
        Ok((r.get(0)?, r.get(1)?))
    })
    .unwrap()
}

fn codes(value: &Value) -> Vec<&str> {
    value["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["code"].as_str().unwrap())
        .collect()
}

fn search_args(query: &str) -> Vec<&str> {
    vec!["search", query, "--agent=codex", "--scope", "all"]
}

#[test]
fn coverage_flag_rebuilds_search_documents_without_reparsing() {
    let fixture = Fixture::new();
    tool_session(&fixture);
    let built = fixture.json(&["index", "--agent=codex"], 0);
    assert_eq!(built["data"]["reparsed"], 1);
    let compact = fixture.json(&search_args("early-literal"), 0);
    assert_eq!(compact["data"]["count"], 0);
    assert_eq!(codes(&compact), ["search_coverage"]);
    assert_eq!(compact["incomplete"], false);
    assert_eq!(
        fixture.json(&search_args("late-literal"), 0)["data"]["count"],
        1
    );
    assert_eq!(
        fixture.json(&search_args("pondered"), 0)["data"]["count"],
        0
    );
    let rebuilt = fixture.json(&["index", "--agent=codex", "--coverage", "full"], 0);
    assert_eq!(rebuilt["data"]["reparsed"], 0);
    assert_eq!(rebuilt["data"]["reused"], 1);
    assert_eq!(
        fs::read_to_string(fixture.root().join(".config/slimetrail/config.toml")).unwrap(),
        "coverage = \"full\"\n"
    );
    assert_eq!(index_settings(&fixture), ("full".into(), None));
    for query in ["early-literal", "late-literal", "pondered"] {
        let full = fixture.json(&search_args(query), 0);
        assert_eq!(full["data"]["count"], 1, "{query}");
        assert_eq!(full["diagnostics"], json!([]));
    }
    let back = fixture.json(&["index", "--agent=codex", "--coverage", "compact"], 0);
    assert_eq!(back["data"]["reparsed"], 0);
    assert_eq!(index_settings(&fixture), ("compact".into(), None));
    let chosen = fixture.json(&search_args("early-literal"), 0);
    assert_eq!(chosen["data"]["count"], 0);
    assert_eq!(chosen["diagnostics"], json!([]));
}

#[test]
fn coverage_flag_repairs_an_invalid_config_and_writes_through_a_symlink() {
    let fixture = Fixture::new();
    tool_session(&fixture);
    let config = fixture.root().join(".config/slimetrail/config.toml");
    fs::create_dir_all(config.parent().unwrap()).unwrap();
    fs::write(&config, "coverage = \"everything\"\n").unwrap();
    fixture.json(&search_args("early-literal"), 2);
    fixture.json(&["index", "--agent=codex", "--coverage", "full"], 0);
    assert_eq!(
        fs::read_to_string(&config).unwrap(),
        "coverage = \"full\"\n"
    );
    let target = fixture.root().join("dotfiles/real.toml");
    fs::create_dir_all(target.parent().unwrap()).unwrap();
    fs::rename(&config, &target).unwrap();
    std::os::unix::fs::symlink(&target, &config).unwrap();
    fixture.json(&["index", "--agent=codex", "--coverage", "compact"], 0);
    assert!(
        fs::symlink_metadata(&config)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(
        fs::read_to_string(&target).unwrap(),
        "coverage = \"compact\"\n"
    );
}

#[test]
fn config_mismatch_is_noted_by_queries_and_reconciled_only_by_index() {
    let fixture = Fixture::new();
    tool_session(&fixture);
    fixture.json(&["index", "--agent=codex"], 0);
    let config = fixture.root().join("elsewhere/custom.toml");
    fs::create_dir_all(config.parent().unwrap()).unwrap();
    fs::write(&config, "coverage = \"full\"\n").unwrap();
    let run = |args: &[&str], code: i32| {
        let output = fixture
            .command()
            .env("SLIMETRAIL_CONFIG", &config)
            .args(["--format", "json"])
            .args(args)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(code), "{output:?}");
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let noted = run(&search_args("early-literal"), 0);
    assert_eq!(noted["data"]["count"], 0);
    assert_eq!(noted["incomplete"], false);
    assert_eq!(codes(&noted), ["coverage_mismatch"]);
    let message = noted["diagnostics"][0]["message"].as_str().unwrap();
    assert!(message.contains("config asks for full"), "{message}");
    assert!(message.contains("run `slimetrail index`"), "{message}");
    assert_eq!(index_settings(&fixture), ("compact".into(), None));
    assert_eq!(run(&["index", "--agent=codex"], 0)["data"]["reparsed"], 0);
    assert_eq!(index_settings(&fixture), ("full".into(), None));
    let full = run(&search_args("early-literal"), 0);
    assert_eq!(full["data"]["count"], 1);
    assert_eq!(full["diagnostics"], json!([]));
    let mismatch = fixture.json(&search_args("early-literal"), 0);
    assert_eq!(mismatch["data"]["count"], 1);
    assert_eq!(mismatch["incomplete"], false);
    assert_eq!(codes(&mismatch), ["coverage_mismatch"]);
    assert!(
        mismatch["diagnostics"][0]["message"]
            .as_str()
            .unwrap()
            .contains("config asks for compact")
    );
    assert_eq!(index_settings(&fixture), ("full".into(), None));
}

#[test]
fn search_reads_sources_while_an_interrupted_coverage_rebuild_is_pending() {
    let fixture = Fixture::new();
    tool_session(&fixture);
    fixture.json(&["index", "--agent=codex"], 0);
    let db = rusqlite::Connection::open(
        fixture
            .root()
            .join("index")
            .join(slimetrail::index::DATABASE),
    )
    .unwrap();
    db.execute("UPDATE settings SET coverage_pending='full'", [])
        .unwrap();
    db.execute("DELETE FROM search_documents", []).unwrap();
    drop(db);
    let live = fixture.json(&search_args("late-literal"), 0);
    assert_eq!(live["data"]["count"], 1);
    assert_eq!(live["incomplete"], false);
    assert_eq!(
        codes(&live),
        ["coverage_rebuild_pending", "search_coverage"]
    );
    let listed = fixture.json(&["sessions", "--agent=codex", "--scope", "all"], 1);
    assert_eq!(codes(&listed), ["coverage_rebuild_pending"]);
    assert_eq!(
        index_settings(&fixture),
        ("compact".into(), Some("full".into()))
    );
    assert_eq!(
        fixture.json(&["index", "--agent=codex"], 0)["data"]["reparsed"],
        0
    );
    assert_eq!(index_settings(&fixture), ("compact".into(), None));
    let complete = fixture.json(&search_args("late-literal"), 0);
    assert_eq!(complete["data"]["count"], 1);
    assert_eq!(codes(&complete), ["search_coverage"]);
}

#[test]
fn compact_kind_filters_name_the_limited_kind() {
    let fixture = Fixture::new();
    tool_session(&fixture);
    for (kind, limited) in [("meta", "--kind meta"), ("tool", "--kind tool")] {
        let mut args = search_args("literal");
        args.extend(["--kind", kind]);
        let value = fixture.json(&args, 0);
        assert_eq!(value["incomplete"], false);
        assert_eq!(codes(&value), ["coverage_excluded"]);
        assert!(
            value["diagnostics"][0]["message"]
                .as_str()
                .unwrap()
                .contains(limited)
        );
    }
    let mut args = search_args("literal");
    args.extend(["--kind", "message"]);
    assert_eq!(codes(&fixture.json(&args, 0)), ["search_coverage"]);
}

#[test]
fn config_file_location_and_validation() {
    let fixture = Fixture::new();
    tool_session(&fixture);
    let xdg = fixture.root().join("xdg");
    let xdg_file = xdg.join("slimetrail/config.toml");
    fs::create_dir_all(xdg_file.parent().unwrap()).unwrap();
    let explicit = fixture.root().join("explicit.toml");
    let run = |env: &[(&str, &Path)]| {
        let mut command = fixture.command();
        for (name, value) in env {
            command.env(name, value);
        }
        command
            .args(["--format", "json"])
            .args(search_args("early-literal"))
            .output()
            .unwrap()
    };
    for (file, env) in [
        (&xdg_file, vec![("XDG_CONFIG_HOME", xdg.as_path())]),
        (
            &explicit,
            vec![
                ("XDG_CONFIG_HOME", xdg.as_path()),
                ("SLIMETRAIL_CONFIG", explicit.as_path()),
            ],
        ),
    ] {
        fs::write(file, "coverage = \"sometimes\"\n").unwrap();
        let output = run(&env);
        assert_eq!(output.status.code(), Some(2));
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains(&file.display().to_string()), "{stderr}");
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(codes(&value), ["fatal"]);
        fs::write(file, "coverage = \"full\"\n").unwrap();
        let output = run(&env);
        assert_eq!(output.status.code(), Some(0));
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(value["data"]["count"], 1);
        assert_eq!(value["diagnostics"], json!([]));
        assert!(
            fixture
                .command()
                .envs(env.iter().copied())
                .args(["index", "--agent=codex"])
                .output()
                .unwrap()
                .status
                .success()
        );
        fs::remove_file(file).unwrap();
    }
    fs::write(&explicit, "coverage = \"full\"\nextra = 1\n").unwrap();
    let output = run(&[("SLIMETRAIL_CONFIG", explicit.as_path())]);
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains(&explicit.display().to_string()), "{stderr}");
    assert!(stderr.contains("unknown field `extra`"), "{stderr}");
    let value: Value = serde_json::from_slice(&run(&[]).stdout).unwrap();
    assert_eq!(codes(&value), ["coverage_mismatch"]);
    assert!(
        value["diagnostics"][0]["message"]
            .as_str()
            .unwrap()
            .contains("config asks for compact")
    );
}

#[cfg(feature = "test-hooks")]
#[test]
fn non_interactive_over_limit_listing_queries_return_index_required_shapes() {
    let fixture = Fixture::new();
    fixture.write("Gated needle");
    let gated = |args: &[&str]| {
        let output = fixture
            .command()
            .env("SLIMETRAIL_TEST_BUILD_LIMIT_MS", "0")
            .args(["--format", "json", "--agent=codex", "--scope", "all"])
            .args(args)
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(1),
            "stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(value["incomplete"], true);
        assert_eq!(value["diagnostics"].as_array().unwrap().len(), 1);
        assert_eq!(value["diagnostics"][0]["code"], "index_required");
        assert_eq!(value["diagnostics"][0]["agent"], "codex");
        value["data"].clone()
    };
    assert_eq!(gated(&["sessions"]), json!({"count":0,"sessions":[]}));
    assert_eq!(
        gated(&["timeline", "--days", "1"]),
        json!({"sessions":[],"daily_active_minutes":{}})
    );
}

#[test]
fn search_includes_scope_hint_when_unindexed_sources_match_outside_requested_scope() {
    let fixture = Fixture::new();
    let projects = fixture.root().join(".claude/projects/app");
    fs::create_dir_all(&projects).unwrap();
    fs::write(
        projects.join("claude.jsonl"),
        json!({"type":"user","sessionId":"claude-sample","uuid":"u1","cwd":fixture.root().join("work/app"),"message":{"content":"needle"}}).to_string() + "\n",
    )
    .unwrap();
    fixture.json(&["index", "--agent=claude"], 0);
    fixture.write("Gated needle");
    let output = fixture
        .command()
        .args(["--format", "json", "--agent=codex,claude", "--cwd"])
        .arg(fixture.root().join("elsewhere/dir"))
        .args(["search", "needle"])
        .output()
        .unwrap();
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        (value["incomplete"].clone(), value["data"]["count"].clone()),
        (json!(false), json!(0))
    );
    assert!(codes(&value).contains(&"search_coverage"), "{value}");
    assert!(siblings_hint(&value).is_some());
}

#[cfg(feature = "test-hooks")]
#[test]
fn index_command_builds_regardless_of_the_estimate() {
    let fixture = Fixture::new();
    fixture.write("Gated needle");
    let index = fixture
        .command()
        .env("SLIMETRAIL_TEST_BUILD_LIMIT_MS", "0")
        .args(["--format", "json", "--agent=codex", "index"])
        .output()
        .unwrap();
    assert_eq!(index.status.code(), Some(0));
    let stats: Value = serde_json::from_slice(&index.stdout).unwrap();
    assert_eq!(stats["data"]["reparsed"], 1);
    let search = fixture
        .command()
        .env("SLIMETRAIL_TEST_BUILD_LIMIT_MS", "0")
        .args([
            "--format",
            "json",
            "--agent=codex",
            "--scope",
            "all",
            "search",
            "needle",
        ])
        .output()
        .unwrap();
    assert_eq!(search.status.code(), Some(0));
    let value: Value = serde_json::from_slice(&search.stdout).unwrap();
    assert_eq!(value["data"]["count"], 1);
}

#[cfg(feature = "test-hooks")]
#[test]
fn index_required_names_the_index_coverage_when_config_differs() {
    let fixture = Fixture::new();
    let projects = fixture.root().join(".claude/projects/app");
    fs::create_dir_all(&projects).unwrap();
    fs::write(
        projects.join("claude.jsonl"),
        json!({"type":"user","sessionId":"claude-sample","uuid":"u1","cwd":fixture.root().join("work/app"),"message":{"content":"needle"}}).to_string() + "\n",
    ).unwrap();
    fixture.json(&["--agent=claude", "index"], 0);
    fixture.write("Gated needle");
    let config = fixture.root().join("config.toml");
    fs::write(&config, "coverage = \"full\"\n").unwrap();
    let output = fixture
        .command()
        .env("SLIMETRAIL_TEST_BUILD_LIMIT_MS", "0")
        .env("SLIMETRAIL_CONFIG", &config)
        .args([
            "--format",
            "json",
            "--agent=codex",
            "--scope",
            "all",
            "sessions",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["diagnostics"][0]["code"], "index_required");
    let message = value["diagnostics"][0]["message"].as_str().unwrap();
    assert!(message.contains("at compact coverage"), "{message}");
}

#[cfg(feature = "test-hooks")]
#[test]
fn non_interactive_exact_queries_read_the_requested_source_over_the_build_limit() {
    let fixture = Fixture::new();
    fixture.write("Published text");
    let exact = |command: &str| {
        let output = fixture
            .command()
            .env("SLIMETRAIL_TEST_BUILD_LIMIT_MS", "0")
            .args(["--format", "json", command, "codex:sample"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        let response: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(response["incomplete"], false);
        assert_eq!(response["diagnostics"], json!([]));
        response["data"].clone()
    };
    assert_eq!(exact("entries")["entries"][0]["text"], "Published text");
    assert!(
        exact("read")["body"]
            .as_str()
            .unwrap()
            .contains("Published text")
    );
    let database = fixture
        .root()
        .join("index")
        .join(slimetrail::index::DATABASE);
    assert!(!database.exists());

    fixture.json(&["--agent=codex", "index"], 0);
    fixture.write("Changed text that is not indexed yet");
    let entries = exact("entries");
    let texts: Vec<_> = entries["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["text"].as_str().unwrap())
        .collect();
    assert_eq!(
        texts,
        ["Changed text that is not indexed yet", "Second reply"]
    );
    assert_eq!(
        exact("read")["body"],
        "2026-10-25T00:30:00Z [user/message]\nChanged text that is not indexed yet\n\n2026-10-25T00:40:00Z [assistant/message]\nSecond reply\n\n"
    );
}

fn run_with_writer_held(fixture: &Fixture, args: &[&str]) -> Vec<u8> {
    use std::time::{Duration, Instant};

    let deadline = Instant::now() + Duration::from_secs(4);
    let mut child = fixture
        .command()
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            let _ = child.kill();
            let output = child.wait_with_output().unwrap();
            panic!("{args:?} waited for the held writer lock: {output:?}");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{args:?}: {output:?}");
    output.stdout
}

#[test]
fn search_ref_reads_appended_entries_before_the_writer_releases_the_index() {
    use std::io::Write;

    let fixture = Fixture::new();
    fixture.write("Original café");
    let path = fixture.root().join("codex/sessions/sample.jsonl");
    let initial = fs::read_to_string(&path).unwrap();
    fs::write(&path, initial.trim_end_matches('\n')).unwrap();
    fixture.json(&["index", "--agent=codex"], 0);
    let before = fixture.json(&["read", "codex:sample", "--mode", "log"], 0);
    let prefix = before["data"]["total_chars"].as_u64().unwrap();
    let lock = fs::File::open(fixture.root().join("index/writer.lock")).unwrap();
    lock.try_lock().unwrap();
    let mut transcript = fs::OpenOptions::new().append(true).open(path).unwrap();
    writeln!(transcript).unwrap();
    for record in [
        json!({"type":"response_item","timestamp":"2026-10-25T00:50:00Z","payload":{"type":"message","role":"assistant","content":"appended 🐌 needle"}}),
        json!({"type":"response_item","timestamp":"2026-10-25T00:51:00Z","payload":{"type":"function_call_output","call_id":"c1","output":"raw tool result"}}),
    ] {
        writeln!(transcript, "{record}").unwrap();
    }

    let run = |args: &[&str]| run_with_writer_held(&fixture, args);
    let refs = run(&[
        "search",
        "--refs-only",
        "--agent=codex",
        "--scope=all",
        "appended 🐌 needle",
    ]);
    let key = std::str::from_utf8(&refs).unwrap().trim();
    assert_eq!(key, "codex:sample");

    let suffix = "2026-10-25T00:50:00Z [assistant/message]\nappended 🐌 needle\n\n2026-10-25T00:51:00Z [function_call_output/tool]\nraw tool result\n\n";
    let split = suffix.chars().position(|ch| ch == '🐌').unwrap() + 1;
    let page = |offset: u64, limit: usize| {
        let output = run(&[
            "read",
            key,
            "--format=json",
            "--mode=log",
            "--agent=codex",
            "--app=unrelated",
            "--scope=current",
            "--kind=meta",
            "--offset",
            &offset.to_string(),
            "--max-chars",
            &limit.to_string(),
        ]);
        let response: Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(response["incomplete"], false);
        assert_eq!(response["diagnostics"], json!([]));
        response["data"].clone()
    };
    let first = page(prefix, split);
    assert_eq!(
        first["body"],
        suffix.chars().take(split).collect::<String>()
    );
    assert_eq!(first["total_chars"], prefix + suffix.chars().count() as u64);
    let next = first["next_offset"].as_u64().unwrap();
    assert_eq!(next, prefix + split as u64);
    let second = page(next, 1000);
    assert_eq!(
        second["body"],
        suffix.chars().skip(split).collect::<String>()
    );
    assert_eq!(second["next_offset"], Value::Null);

    let output = run(&[
        "entries",
        key,
        "--format=json",
        "--agent=codex",
        "--app=unrelated",
        "--kind=meta",
    ]);
    let entries: Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(entries["incomplete"], false);
    assert_eq!(
        entries["data"]["session"]["last_ts"],
        "2026-10-25T00:51:00Z"
    );
    let stream: Vec<_> = entries["data"]["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| json!([entry["index"], entry["text"]]))
        .collect();
    assert_eq!(
        stream,
        [
            json!([0, "Original café"]),
            json!([1, "Second reply"]),
            json!([2, "appended 🐌 needle"]),
            json!([3, "raw tool result"])
        ]
    );
    drop(lock);
}

#[test]
fn search_worker_publishes_overlapping_requests_and_separate_roots_after_the_writer_releases() {
    let fixture = Fixture::new();
    let other = Fixture::new();
    let index = fixture.root().join("index");
    fixture.write("original");
    fixture.json(&["index", "--agent=codex"], 0);
    let lock = fs::File::open(index.join("writer.lock")).unwrap();
    lock.lock().unwrap();
    fixture.write("persisted first codex match");
    let output = fixture
        .command()
        .env("TZ", "Invalid/Zone")
        .args(["--time-zone", "UTC", "--format", "json"])
        .args(search_args("persisted first codex match"))
        .output()
        .unwrap();
    assert!(output.status.success());
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["data"]["count"], 1);

    let projects = fixture.root().join(".claude/projects/app");
    fs::create_dir_all(&projects).unwrap();
    fs::write(
        projects.join("claude.jsonl"),
        json!({"type":"user","sessionId":"claude-sample","uuid":"u1","cwd":fixture.root().join("work/app"),"message":{"content":"persisted claude match"}}).to_string() + "\n",
    )
    .unwrap();
    let overlapping = fixture.json(
        &[
            "--agent=codex,claude",
            "--scope",
            "all",
            "search",
            "persisted",
        ],
        0,
    );
    assert_eq!(overlapping["data"]["count"], 2);

    other.write("persisted other codex match");
    let separate = other
        .command_for_index(&index)
        .current_dir(other.root())
        .env("CODEX_HOME", "./codex")
        .args(["--format", "json"])
        .args(search_args("persisted other codex match"))
        .output()
        .unwrap();
    assert!(separate.status.success(), "{separate:?}");
    let value: Value = serde_json::from_slice(&separate.stdout).unwrap();
    assert_eq!(value["data"]["count"], 1);

    let lease = fs::File::open(index.join("search-refresh.lock")).unwrap();
    assert!(matches!(
        lease.try_lock(),
        Err(fs::TryLockError::WouldBlock)
    ));
    drop(lock);
    wait_for_published_matches(&index, "persisted %", (3, 2));
}

#[test]
fn search_worker_yields_a_busy_writer_and_a_later_search_drains_its_requests() {
    let fixture = Fixture::new();
    let other = Fixture::new();
    let index = fixture.root().join("index");
    fixture.write("original");
    fixture.json(&["index", "--agent=codex"], 0);
    let writer = fs::File::open(index.join("writer.lock")).unwrap();
    writer.lock().unwrap();

    fixture.write("queued first codex match");
    let first = fixture.json(&search_args("queued first codex match"), 0);
    assert_eq!(first["data"]["count"], 1);
    let lease = fs::File::open(index.join("search-refresh.lock")).unwrap();
    assert!(matches!(
        lease.try_lock(),
        Err(fs::TryLockError::WouldBlock)
    ));
    let start = Instant::now();
    loop {
        match lease.try_lock() {
            Ok(()) => break,
            Err(fs::TryLockError::WouldBlock) => {
                assert!(
                    start.elapsed() < Duration::from_secs(8),
                    "refresh worker stayed behind a busy writer"
                );
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(error) => panic!("search refresh lease failed: {error}"),
        }
    }
    drop(lease);
    drop(writer);

    other.write("queued other codex match");
    let second = other
        .command_for_index(&index)
        .args(["--format", "json"])
        .args(search_args("queued other codex match"))
        .output()
        .unwrap();
    assert!(second.status.success(), "{second:?}");
    let value: Value = serde_json::from_slice(&second.stdout).unwrap();
    assert_eq!(value["data"]["count"], 1);
    wait_for_published_matches(&index, "queued %", (2, 2));
}

fn wait_for_published_matches(index: &Path, pattern: &str, expected: (u64, u64)) {
    let db = rusqlite::Connection::open(index.join(slimetrail::index::DATABASE)).unwrap();
    let start = Instant::now();
    loop {
        let persisted: (u64, u64) = db.query_row(
            "SELECT count(*), count(DISTINCT namespace) FROM entries WHERE (text || text_tail) LIKE ?1",
            [pattern],
            |r| Ok((r.get(0)?, r.get(1)?)),
        ).unwrap();
        if persisted == expected {
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "background refresh did not publish {expected:?} matches for {pattern:?}, got {persisted:?}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn session_filters_and_time_sorts_reach_search_output() {
    let fixture = Fixture::new();
    fixture.write("needle");
    let app = fixture.root().join("work");
    let app = app.to_str().unwrap();
    let refs = |args: &[&str]| -> Vec<String> {
        let value = fixture.json(&[&["search", "needle", "--agent=codex"], args].concat(), 0);
        value["data"]["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|hit| hit["ref"].as_str().unwrap().to_owned())
            .collect()
    };
    let sample = vec!["codex:sample".to_owned()];
    assert_eq!(refs(&["--cwd", app, "--scope", "subtree"]), sample);
    assert_eq!(
        refs(&[
            "--scope",
            "all",
            "--branch",
            "main",
            "--archived",
            "exclude"
        ]),
        sample
    );
    assert_eq!(
        refs(&["--scope", "all", "--archived", "only"]),
        Vec::<String>::new()
    );
    assert_eq!(refs(&["--scope", "all", "--branch", ""]), sample);
    assert_eq!(
        refs(&["--scope", "all", "--branch", "other"]),
        Vec::<String>::new()
    );
    assert_eq!(
        refs(&["--cwd", "/elsewhere", "--session", "codex:sample"]),
        sample
    );
    let first = fixture.json(
        &[
            "search",
            "needle",
            "--agent=codex",
            "--scope",
            "all",
            "--sort",
            "first-match",
        ],
        0,
    );
    assert_eq!(first["data"]["sort"], "first-match");
    assert_eq!(
        first["data"]["results"][0]["first_match_ts"],
        "2026-10-25T00:30:00Z"
    );
    let text = fixture.run(&[
        "search",
        "Second",
        "--agent=codex",
        "--scope",
        "all",
        "--sort",
        "first-match",
    ]);
    let text = String::from_utf8(text.stdout).unwrap();
    assert!(
        text.contains("\nFirst match: 2026-10-25T00:40:00Z\n"),
        "{text}"
    );
    let conflict = fixture.json(
        &["sessions", "--agent=claude", "--session", "codex:sample"],
        2,
    );
    assert!(
        conflict["diagnostics"][0]["message"]
            .as_str()
            .unwrap()
            .contains("session reference conflicts with agent selection")
    );
    let oldest = fixture.run(&[
        "search",
        "Second",
        "--agent=codex",
        "--sort",
        "oldest",
        "--scope",
        "all",
    ]);
    let oldest = String::from_utf8(oldest.stdout).unwrap();
    assert!(
        oldest.contains("\nStarted: 2026-10-25T00:30:00Z\n"),
        "{oldest}"
    );
}

#[test]
fn session_refs_limit_agents_and_timeline_applies_session_branch_and_archived_filters() {
    let fixture = Fixture::new();
    fixture.write("needle");
    let sample = vec!["codex:sample".to_owned()];
    let listed = fixture.json(&["sessions", "--session", "codex:sample"], 0);
    assert_eq!(listed["data"]["sessions"][0]["ref"], "codex:sample");
    assert_eq!(listed["data"]["count"], 1);
    let window = ["timeline", "--since", "2026-10-01", "--until", "2026-11-01"];
    let timeline = |args: &[&str]| -> Vec<String> {
        fixture.json(&[&window[..], args].concat(), 0)["data"]["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|session| session["ref"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(
        timeline(&["--cwd", "/elsewhere", "--session", "codex:sample"]),
        sample
    );
    assert_eq!(
        timeline(&["--agent=codex", "--scope", "all", "--branch", "main"]),
        sample
    );
    assert_eq!(
        timeline(&["--agent=codex", "--scope", "all", "--archived", "only"]),
        Vec::<String>::new()
    );
}
