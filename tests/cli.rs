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

    fn write_claude(&self, text: &str) {
        let projects = self.root().join(".claude/projects/app");
        fs::create_dir_all(&projects).unwrap();
        fs::write(projects.join("claude.jsonl"), json!({"type":"user","sessionId":"claude-sample","uuid":"u1","cwd":self.root().join("work/app"),"message":{"content":text}}).to_string() + "\n").unwrap();
    }

    fn make_claude_unreadable(&self) {
        let claude = self.root().join(".claude");
        fs::create_dir_all(&claude).unwrap();
        fs::write(claude.join("projects"), "not a directory").unwrap();
    }

    fn write(&self, text: &str) {
        self.write_at(&self.root().join("work/app"), text);
    }
    fn write_at(&self, cwd: &Path, text: &str) {
        self.write_session("sample", cwd, text);
    }
    fn write_session(&self, id: &str, cwd: &Path, text: &str) {
        let records = [
            json!({"type":"session_meta","payload":{"id":id,"cwd":cwd,"git":{"branch":"main"}}}),
            json!({"type":"response_item","timestamp":"2026-10-25T00:30:00Z","payload":{"type":"message","role":"user","content":text}}),
            json!({"type":"response_item","timestamp":"2026-10-25T00:40:00Z","payload":{"type":"message","role":"assistant","content":"Second reply"}}),
        ];
        fs::write(
            self.root().join(format!("codex/sessions/{id}.jsonl")),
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
    fn search(&self, args: &[&str], code: i32) -> Value {
        self.json(
            &[&["search"], args, &["--agent=codex", "--scope", "all"]].concat(),
            code,
        )
    }
    fn occurrences(&self, args: &[&str]) -> u64 {
        let value = self.search(args, 0);
        value["data"]["results"][0]["matches"].as_u64().unwrap_or(0)
    }
}

#[test]
fn existing_single_pattern_stdout_is_unchanged() {
    let fixture = Fixture::new();
    fixture.write_at(
        Path::new("/fixture/slimetrail/work/app"),
        "Alpha alpha2 alpha. Beta42, beta17. café 🐌",
    );
    let encoded_source = json!(fixture.root().join("codex/sessions/sample.jsonl")).to_string();
    let base = ["search", "--scope", "all", "--agent=codex"];
    for (args, text, json) in [
        (
            &["alpha"][..],
            include_str!("fixtures/search/literal.txt"),
            include_str!("fixtures/search/literal.json"),
        ),
        (
            &["-E", "Beta[0-9]+"],
            include_str!("fixtures/search/regex.txt"),
            include_str!("fixtures/search/regex.json"),
        ),
        (
            &["-w", "alpha", "--with-locations"],
            include_str!("fixtures/search/word-locations.txt"),
            include_str!("fixtures/search/word-locations.json"),
        ),
    ] {
        for (format, expected) in [("text", text), ("json", json)] {
            let output = fixture.run(&[base.as_slice(), args, &["--format", format]].concat());
            assert_eq!(output.status.code(), Some(0), "{args:?} {format}");
            let expected =
                expected.replace(r#""/fixture/codex/sessions/sample.jsonl""#, &encoded_source);
            assert_eq!(output.stdout, expected.as_bytes(), "{args:?} {format}");
        }
    }
}

#[test]
fn repeated_patterns_keep_input_order_and_count_nonoverlapping_matches() {
    let fixture = Fixture::new();
    fixture.write("retry retrying Foo foo BAR xbar -foo");
    let data = fixture.search(&["retry", "-e", "try"], 0)["data"].clone();
    assert_eq!(data["query"], "retry");
    assert_eq!(data["patterns"], json!(["retry", "try"]));
    assert_eq!(data["results"][0]["matches"], 2);
    assert_eq!(fixture.occurrences(&["-w", "-e", "retry", "-e", "bar"]), 2);
    assert_eq!(fixture.occurrences(&["-w", "-e", "Foo", "-e", "bar"]), 2);
    let dash = fixture.search(&["-e", "-foo"], 0);
    assert_eq!(dash["data"]["query"], "-foo");
    assert_eq!(dash["data"]["results"][0]["matches"], 1);
    assert!(dash["data"].get("patterns").is_none());
}

#[test]
fn pattern_files_accept_bom_crlf_and_blank_lines() {
    let fixture = Fixture::new();
    fixture.write("needle berry SECOND aaaa");
    let first = fixture.root().join("first.patterns");
    let second = fixture.root().join("second.patterns");
    fs::write(&first, "\u{feff}needle\r\n\r\nberry\r").unwrap();
    fs::write(&second, "berry\nsecond\n").unwrap();
    let actual = fixture.search(
        &[
            "-f",
            first.to_str().unwrap(),
            "-f",
            second.to_str().unwrap(),
        ],
        0,
    );
    let expected = fixture.search(&["-e", "needle", "-e", "berry", "-e", "second"], 0);
    assert_eq!(actual, expected);
    assert_eq!(actual["data"]["results"][0]["matches"], 4);
    fs::write(&first, "berry\n").unwrap();
    for (first_pattern, second_pattern, matches) in [("aa", "aaa", 3), ("aaa", "aa", 2)] {
        let output = fixture.search(
            &[
                first_pattern,
                "-e",
                second_pattern,
                "-f",
                first.to_str().unwrap(),
            ],
            0,
        );
        assert_eq!(
            output["data"]["patterns"],
            json!([first_pattern, second_pattern, "berry"])
        );
        assert_eq!(output["data"]["results"][0]["matches"], matches);
    }
}

#[test]
fn pattern_files_report_path_and_apply_the_limit_to_distinct_patterns() {
    let fixture = Fixture::new();
    fixture.write("needle");
    let path = fixture.root().join("terms.patterns");
    let args = ["-f", path.to_str().unwrap()];
    let diagnostic = |args| fixture.search(args, 2)["diagnostics"][0]["message"].to_string();
    assert!(diagnostic(&args).contains("terms.patterns"));
    fs::write(&path, [0xff]).unwrap();
    let invalid = diagnostic(&args);
    assert!(invalid.contains("terms.patterns") && invalid.contains("utf-8"));
    fs::write(&path, "\u{feff}\r\n\n").unwrap();
    assert!(diagnostic(&args).contains("no search pattern"));
    let terms = (0..257)
        .map(|i| format!("word{i}"))
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(&path, terms).unwrap();
    assert!(diagnostic(&args).contains("at most 256 distinct search patterns"));
    fs::write(&path, "needle\n".repeat(300)).unwrap();
    assert_eq!(fixture.search(&args, 0)["data"]["results"][0]["matches"], 1);
    assert!(diagnostic(&["-f", "-", "-f", "-"]).contains("may only be specified once"));
    let bare = fixture.run(&["search", "--format=json"]);
    assert_eq!(bare.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&bare.stderr).contains("required arguments"));
    assert_eq!(bare.stdout, [] as [u8; 0]);
}

#[test]
fn multiple_regexes_keep_comments_and_capture_names_local() {
    let fixture = Fixture::new();
    fixture.write("retry berry xxx");
    for mode in [&[][..], &["-w"]] {
        let args = &[
            mode,
            &[
                "-E",
                "-e",
                "(?x)(?<word>retry) # any comment",
                "-e",
                "(?<word>berry)",
            ],
        ]
        .concat();
        assert_eq!(fixture.occurrences(args), 2);
    }
    let diagnostic = |pattern| {
        fixture.search(&["-E", "-e", pattern, "-e", "retry"], 2)["diagnostics"][0]["message"]
            .to_string()
    };
    assert!(diagnostic("x*").contains("pattern 1 can match empty text"));
    assert!(diagnostic(r"\b").contains("pattern 1 can match empty text"));
    assert!(diagnostic("(").contains("regular expression (pattern 1)"));
    assert!(diagnostic("[a-z]{9999999}").contains("patterns are too large to compile"));
    assert_eq!(fixture.occurrences(&["-E", "x*"]), 1);
}

#[test]
fn single_pattern_diagnostics_distinguish_syntax_from_size() {
    let fixture = Fixture::new();
    let pattern_file = fixture.root().join("regex.patterns");
    for (pattern, message) in [
        (
            "syntheticmarker(",
            "invalid or unsupported regular expression (pattern 1)",
        ),
        ("[a-z]{9999999}", "patterns are too large to compile"),
    ] {
        fs::write(&pattern_file, pattern).unwrap();
        for args in [
            ["-E", "-e", pattern],
            ["-E", "-f", pattern_file.to_str().unwrap()],
        ] {
            assert_eq!(
                fixture.search(&args, 2)["diagnostics"][0]["message"],
                format!("invalid argument: {message}")
            );
        }
        assert_eq!(
            fixture.search(&["-E", pattern], 2)["diagnostics"][0]["message"],
            "invalid argument: invalid or unsupported regular expression"
        );
    }
}

#[test]
fn pattern_file_errors_keep_the_operand_and_escape_stderr() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.root().join("-")).unwrap();
    let run = |path| {
        fixture
            .command()
            .current_dir(fixture.root())
            .args(["search", "--format=json", "--agent=codex"])
            .arg(format!("--file={path}"))
            .output()
            .unwrap()
    };
    let directory = run("-/");
    assert_eq!(directory.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&directory.stderr);
    assert!(stderr.contains("I/O failure at -/"), "{stderr}");
    let newline = run("first\nsecond.patterns");
    assert_eq!(newline.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&newline.stderr);
    assert_eq!(stderr.lines().count(), 1);
    assert!(stderr.contains(r"first\nsecond.patterns"));
    let data: Value = serde_json::from_slice(&newline.stdout).unwrap();
    assert!(
        data["diagnostics"][0]["message"]
            .as_str()
            .unwrap()
            .contains("first\nsecond.patterns")
    );
}

#[test]
fn invalid_search_bounds_are_reported_before_opening_pattern_files() {
    let fixture = Fixture::new();
    let absent = fixture.root().join("absent.patterns");
    for (args, expected) in [
        (&["--max-results=0"][..], "max_results must be positive"),
        (
            &[
                "--since=2026-10-25T00:00:00Z",
                "--until=2026-10-24T00:00:00Z",
            ],
            "since must precede until",
        ),
    ] {
        let args = [&["-f", absent.to_str().unwrap()][..], args].concat();
        assert_eq!(
            fixture.search(&args, 2)["diagnostics"][0]["message"],
            format!("invalid argument: {expected}")
        );
    }
}

#[test]
fn session_boolean_flags_echo_their_patterns_and_keep_case_independent() {
    let fixture = Fixture::new();
    fixture.write("TIMEOUT retry rollback -x");
    let args = [
        "-e",
        "timeout",
        "-e",
        "retry",
        "--all-match",
        "--not",
        "Rollback",
    ];
    let result = fixture.search(&args, 0);
    assert_eq!(result["data"]["all_match"], true);
    assert_eq!(result["data"]["not"], json!(["Rollback"]));
    assert_eq!(result["data"]["results"][0]["matches"], 2);
    assert_eq!(
        fixture.search(&[&args[..], &["--not", "-x"]].concat(), 0)["data"]["results"],
        json!([])
    );
    let invalid = fixture.search(&["-E", "timeout", "--not", "x*"], 2);
    assert!(
        invalid["diagnostics"][0]["message"]
            .as_str()
            .unwrap()
            .contains("pattern 2 can match empty text")
    );
}

#[test]
fn combined_pattern_budget_deduplicates_before_opening_inputs() {
    let fixture = Fixture::new();
    fixture.write("needle");
    let absent = fixture.root().join("absent.patterns");
    let terms: Vec<_> = (0..255).map(|id| format!("other{id}")).collect();
    let mut args: Vec<_> = ["-e", "needle"]
        .into_iter()
        .chain(terms.iter().flat_map(|term| ["--not", term.as_str()]))
        .chain(["--not", terms[0].as_str()])
        .collect();
    let result = fixture.search(&args, 0);
    assert_eq!(result["data"]["not"], json!(terms));
    assert_eq!(result["data"]["results"][0]["matches"], 1);
    args.extend(["-e", "extra", "-f", absent.to_str().unwrap()]);
    assert_eq!(
        fixture.search(&args, 2)["diagnostics"][0]["message"],
        "invalid argument: at most 256 distinct search patterns are supported"
    );
}

#[test]
fn count_search_outputs_uncapped_totals_in_both_formats() {
    let fixture = Fixture::new();
    let cwd = fixture.root().join("work/app");
    for (id, body) in [
        ("one", "needle"),
        ("two", "needle needle"),
        ("three", "needle needle needle"),
    ] {
        fixture.write_session(id, &cwd, body);
    }
    for limit in ["0", "1"] {
        let args = [
            "needle",
            "-c",
            "--max-results",
            limit,
            "--sort",
            "recent",
            "--with-locations",
            "--max-snippets",
            "6",
            "--context",
            "250",
        ];
        let output =
            fixture.run(&[&["search", "--scope=all", "--agent=codex"][..], &args].concat());
        assert_eq!(output.status.code(), Some(0));
        assert_eq!(output.stdout, b"Matching sessions: 3\nMatches: 6\n");
        let data = &fixture.search(&args, 0)["data"];
        assert_eq!(data["count"], 0);
        assert_eq!(data["results"], json!([]));
        assert_eq!(
            data["total"],
            json!({"sessions":3, "matches":6, "by_kind":{"message":6}})
        );
    }
    let output = fixture.run(&["search", "needle", "--agent=codex", "--count", "-l"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("--count cannot be combined"));
}

#[test]
fn count_search_uses_totals_for_siblings_hints_and_preserves_partial_status() {
    let fixture = Fixture::new();
    fixture.write("needle");
    let cwd = fixture.root().join("work/app");
    let args = |query| {
        [
            "search",
            query,
            "--count",
            "--agent=codex",
            "--cwd",
            cwd.to_str().unwrap(),
        ]
    };
    let codes = |query| {
        fixture.json(&args(query), 0)["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .map(|value| value["code"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(codes("needle"), ["search_coverage"]);
    assert_eq!(codes("other"), ["search_coverage", "siblings_scope"]);
    fixture.make_claude_unreadable();
    let partial = fixture.run(&[
        "search",
        "needle",
        "--count",
        "--agent=codex,claude",
        "--scope=all",
    ]);
    assert_eq!(partial.status.code(), Some(1));
    assert_eq!(
        partial.stdout,
        b"Matching sessions: 1 (search incomplete)\nMatches: 1\n"
    );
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
    fixture.make_claude_unreadable();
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
fn search_roles_are_exact_and_comma_separated_or_repeated() {
    let fixture = Fixture::new();
    fixture.write("Second input");
    for (flags, matches) in [
        (&["--role", "assistant,user", "--role", "unknown"][..], 2),
        (&["--role", "assistant", "--role", "user"][..], 2),
        (&["--role", "User"][..], 0),
        (&["--role", "assistant", "--human-only"][..], 0),
        (&["--human-only"][..], 1),
    ] {
        assert_eq!(fixture.occurrences(&[&["Second"], flags].concat()), matches);
    }
    let non_search = fixture.run(&["sessions", "--role", "user"]);
    assert_eq!(non_search.status.code(), Some(2));
}

#[test]
fn search_date_bounds_are_independent_and_cover_a_local_dst_day() {
    let fixture = Fixture::new();
    let path = fixture.root().join("codex/sessions/sample.jsonl");
    let records = [
        (Some("2026-11-01T03:59:59.999Z"), "needle before"),
        (Some("2026-11-01T04:00:00Z"), "needle start"),
        (Some("2026-11-02T04:59:59.999Z"), "needle late"),
        (Some("2026-11-02T05:00:00Z"), "needle after"),
        (Some("2090-01-01T00:00:00Z"), "needle future"),
        (None, "needle untimed"),
    ];
    let mut transcript = json!({"type":"session_meta","payload":{"id":"sample"}}).to_string();
    for (timestamp, content) in records {
        transcript.push('\n');
        transcript.push_str(&json!({"type":"response_item","timestamp":timestamp,"payload":{"type":"message","role":"user","content":content}}).to_string());
    }
    fs::write(&path, transcript + "\n").unwrap();
    let query = |flags: &[&str]| {
        fixture.json(
            &[
                &[
                    "search",
                    "needle",
                    "--agent=codex",
                    "--scope=all",
                    "--time-zone=America/New_York",
                ],
                flags,
            ]
            .concat(),
            0,
        )
    };
    let day = ["--since", "2026-11-01", "--until", "2026-11-01"];
    let local = query(&day);
    let hit = &local["data"]["results"][0];
    assert_eq!(hit["ref"], "codex:sample");
    assert_eq!(hit["matches"], 2);
    assert_eq!(hit["score"], 6);
    assert_eq!(hit["first_match_ts"], "2026-11-01T04:00:00Z");
    assert_eq!(
        hit["snippets"],
        json!(["[user/message] needle start", "[user/message] needle late"])
    );
    let mixed = query(&[
        "--since",
        "2026-11-01T00:00:00",
        "--until",
        "2026-11-02T01:00:00-04:00",
    ]);
    assert_eq!(mixed["data"], local["data"]);
    assert_eq!(
        query(&["--until", "2026-11-01"])["data"]["results"][0]["matches"],
        3
    );
    assert_eq!(
        query(&["--since", "2026-11-01"])["data"]["results"][0]["matches"],
        4
    );
    assert_eq!(
        query(&["--since", "2090-01-01T00:00:00Z"])["data"]["results"][0]["matches"],
        1
    );

    assert_eq!(
        query(&["--since", "20261101", "--until", "20261101"])["data"],
        local["data"]
    );
    let day_and_freshness = [&day[..], &["--days", "7"]].concat();
    assert_eq!(query(&day_and_freshness)["data"], local["data"]);
    fs::File::open(path)
        .unwrap()
        .set_modified(std::time::SystemTime::UNIX_EPOCH)
        .unwrap();
    assert_eq!(query(&day_and_freshness)["data"]["results"], json!([]));
    assert_eq!(query(&day)["data"]["results"][0]["matches"], 2);
}

#[test]
fn search_rejects_bad_entry_bounds_without_writing_the_index() {
    let fixture = Fixture::new();
    fixture.write("needle");
    for (flags, message, zone) in [
        (
            &["--since", "bad"][..],
            "expected ISO date or datetime",
            "UTC",
        ),
        (
            &["--since", "2026-11-01T01:30:00"][..],
            "ambiguous or nonexistent local datetime",
            "America/New_York",
        ),
        (
            &["--until", "9999-12-30T12:00:00-20:00"][..],
            "invalid timestamp",
            "UTC",
        ),
        (&["--until", "9999-12-31"][..], "invalid timestamp", "UTC"),
        (
            &["--since", "2026-11-01T12:00:00+25:59:59.999"][..],
            "expected ISO date or datetime",
            "UTC",
        ),
        (&["--since", "9999-12-31"][..], "invalid timestamp", "UTC"),
        (
            &["--since", "2026-03-08T02:30:00"][..],
            "ambiguous or nonexistent local datetime",
            "America/New_York",
        ),
        (
            &[
                "--since",
                "2026-11-01T00:00:00.000100Z",
                "--until",
                "2026-11-01T00:00:00.000900Z",
            ][..],
            "since must precede until",
            "UTC",
        ),
        (
            &["--since", "2026-11-02", "--until", "2026-10-31"][..],
            "since must precede until",
            "UTC",
        ),
    ] {
        let args = [
            &["search", "needle", "--agent=codex", "--time-zone", zone],
            flags,
        ]
        .concat();
        let result = fixture.json(&args, 2);
        assert_eq!(result["data"], Value::Null);
        assert!(
            result["diagnostics"][0]["message"]
                .as_str()
                .unwrap()
                .contains(message),
            "{result}"
        );
        assert!(!fixture.root().join("index").exists());
    }
    let text = fixture.run(&["search", "needle", "--since", "bad", "--agent=codex"]);
    assert_eq!(text.status.code(), Some(2));
    assert_eq!(text.stdout, b"");
    assert!(!fixture.root().join("index").exists());
}

#[test]
fn read_pages_concatenate_unicode_and_entries_finalize_metadata() {
    let fixture = Fixture::new();
    fixture.write("café 🐌 needle");
    let full = fixture.json(&["read", "codex:sample"], 0);
    assert_eq!(
        full,
        fixture.json(&["read", "codex:sample", "--mode=lite"], 0)
    );
    assert_eq!(full["data"]["mode"], "lite");
    let body = full["data"]["body"].as_str().unwrap();
    assert!(!body.contains("[entry "));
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
    for command in [
        "search", "read", "timeline", "index", "forget", "sessions", "entries", "tail",
    ] {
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
    let default_all = fixture.json(&["sessions", "--scope", "all"], 0);
    assert_eq!(default_all["incomplete"], false);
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
                "AGENT_HARNESS must name one of antigravity, claude, codex, cursor, devin, droid, opencode, pi"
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
    fixture.write_claude("needle");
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
        0,
    );
    assert_eq!(all["incomplete"], false);
    assert_eq!(
        all["data"]["agents"],
        json!([
            "antigravity",
            "claude",
            "codex",
            "cursor",
            "devin",
            "droid",
            "opencode",
            "pi",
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
    assert_eq!(output.status.code(), Some(0));
    let selected: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(selected["incomplete"], false);
    assert_eq!(selected["data"]["agents"], all["data"]["agents"]);
    assert_eq!(selected["data"]["count"], 2);
}

#[test]
fn agent_selectors_accept_comma_separated_names() {
    let fixture = Fixture::new();
    fixture.write("needle");
    fixture.write_claude("needle");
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
fn antigravity_selectors_and_root_override_reach_every_read_path() {
    let fixture = Fixture::new();
    let mut ctx = support::context(fixture.root());
    ctx.roots.antigravity_data = fixture.root().join("agy-store");
    let store = support::antigravity_summary(&ctx);
    support::antigravity_legacy(&ctx, &store, "main", "Antigravity needle");
    let run = |args: &[&str]| {
        let output = fixture
            .command()
            .env("ANTIGRAVITY_APP_DATA_DIR", fixture.root().join("unrelated"))
            .env("ANTIGRAVITY_DATA_DIR", &ctx.roots.antigravity_data)
            .env("AGENT_HARNESS", "Antigravity")
            .args(["--format", "json"])
            .args(args)
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let tail = run(&["tail", "antigravity:main"]);
    assert_eq!(tail["data"]["entries"][0]["text"], "Antigravity needle");
    assert!(!fixture.root().join("index").exists());
    let list = run(&["sessions", "--agent=current", "--scope=all"]);
    assert_eq!(list["data"]["sessions"][0]["ref"], "antigravity:main");
    let read = run(&["read", "antigravity:main"]);
    assert!(
        read["data"]["body"]
            .as_str()
            .unwrap()
            .contains("Antigravity needle")
    );
    let entries = run(&["entries", "antigravity:main"]);
    assert_eq!(entries["data"]["entries"][0]["text"], "Antigravity needle");
    let search = run(&["search", "needle", "--agent=antigravity", "--scope=all"]);
    assert_eq!(search["data"]["results"][0]["ref"], "antigravity:main");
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
    let missing = fixture.json(&["read", "codex:sample", "--around-entry=2"], 2);
    assert!(
        missing["diagnostics"][0]["message"]
            .as_str()
            .unwrap()
            .contains("re-search")
    );
    let visible = fixture.json(&["read", "codex:sample", "--around-entry=1"], 2);
    assert_eq!(visible["diagnostics"][0]["message"], "invalid timestamp");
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
    tool_session_with_output(
        fixture,
        &format!("early-literal {} late-literal", "x".repeat(10_000)),
    );
}

fn tool_session_with_output(fixture: &Fixture, output: &str) {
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

#[test]
fn compact_tool_snippet_jumps_to_the_full_log_entry() {
    let fixture = Fixture::new();
    tool_session(&fixture);
    let mut args = search_args("late-literal");
    args.push("--with-locations");
    let result = fixture.json(&args, 0);
    let hit = &result["data"]["results"][0];
    assert!(
        !hit["snippets"][0]
            .as_str()
            .unwrap()
            .contains("early-literal")
    );
    assert_eq!(hit["snippet_locations"], json!([0]));
    let key = hit["ref"].as_str().unwrap();
    let index = hit["snippet_locations"][0].as_u64().unwrap().to_string();
    let args = ["read", key, "--around-entry", &index, "--entry-context=0"];
    let page = fixture.json(&args, 0);
    assert_eq!(page["data"]["mode"], "log");
    let body = format!(
        "[entry 0] 2026-10-25T00:30:00Z [function_call_output/tool]\nearly-literal {} late-literal\n\n",
        "x".repeat(10_000)
    );
    assert_eq!(page["data"]["body"], body);
    let truncated = fixture.run(&[&args[..], &["--max-chars=4"]].concat());
    assert_eq!(truncated.status.code(), Some(0));
    assert_eq!(truncated.stdout, b"[ent");
    assert_eq!(truncated.stderr, b"Transcript truncated; continue with --offset 4 --around-entry 0 --entry-context 0 --mode log\n");
}

#[test]
fn window_text_escapes_tool_output_after_pagination_without_changing_json_or_ordinary_read() {
    let fixture = Fixture::new();
    let raw = "α\x1b[31mred\r\nβ\t\u{202e}\u{2069}\u{85}\0end";
    tool_session_with_output(&fixture, raw);
    let args = [
        "read",
        "codex:tool",
        "--around-entry=0",
        "--entry-context=0",
    ];
    let heading = "2026-10-25T00:30:00Z [function_call_output/tool]\n";
    let body = format!("[entry 0] {heading}{raw}\n\n");
    let escaped = format!(
        "[entry 0] {heading}α\\u{{1b}}[31mred\\r\nβ\\t\\u{{202e}}\\u{{2069}}\\u{{85}}\\u{{0}}end\n\n"
    );
    let whole = fixture.json(&args, 0);
    assert_eq!(whole["data"]["body"], body);
    assert_eq!(whole["data"]["total_chars"], body.chars().count());
    let output = fixture.run(&args);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, escaped.as_bytes());
    let ordinary = fixture.run(&["read", "codex:tool", "--mode=log"]);
    assert!(ordinary.status.success(), "{ordinary:?}");
    let ordinary_prefix = format!("{heading}{raw}\n\n");
    assert!(ordinary.stdout.starts_with(ordinary_prefix.as_bytes()));

    let split = body.chars().position(|ch| ch == '\x1b').unwrap() + 1;
    let split_value = split.to_string();
    let first_args = [&args[..], &["--max-chars", &split_value]].concat();
    let first = fixture.run(&first_args);
    assert!(first.status.success(), "{first:?}");
    assert!(first.stdout.ends_with(b"\\u{1b}"));
    assert_eq!(
        first.stderr,
        format!("Transcript truncated; continue with --offset {split} --around-entry 0 --entry-context 0 --mode log\n").into_bytes()
    );
    let first_json = fixture.json(&first_args, 0);
    assert_eq!(first_json["data"]["next_offset"], split);
    assert_eq!(
        first_json["data"]["body"],
        body.chars().take(split).collect::<String>()
    );
    let second_args = [&args[..], &["--offset", &split_value]].concat();
    let second = fixture.run(&second_args);
    assert!(second.status.success(), "{second:?}");
    assert_eq!([first.stdout, second.stdout].concat(), escaped.as_bytes());
    assert_eq!(
        fixture.json(&second_args, 0)["data"]["body"],
        body.chars().skip(split).collect::<String>()
    );
}

#[test]
fn window_reports_hidden_and_missing_targets_after_source_status_is_known() {
    use std::io::Write;

    let fixture = Fixture::new();
    tool_session(&fixture);
    let visible = [
        "read",
        "codex:tool",
        "--around-entry=0",
        "--entry-context=0",
    ];
    let hidden = ["read", "codex:tool", "--around-entry=0", "--mode=full"];
    let missing = [
        "read",
        "codex:tool",
        "--around-entry=18446744073709551615",
        "--entry-context=18446744073709551615",
    ];
    let full = fixture.json(&visible, 0);
    for (args, hint) in [
        (hidden.as_slice(), "use --mode log"),
        (missing.as_slice(), "re-search"),
    ] {
        let result = fixture.json(args, 2);
        assert_eq!(result["data"], Value::Null);
        assert_eq!(codes(&result), ["fatal"]);
        assert!(
            result["diagnostics"][0]["message"]
                .as_str()
                .unwrap()
                .contains(hint)
        );
    }

    let path = fixture.root().join("codex/sessions/tool.jsonl");
    let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
    writeln!(file, "malformed after requested window").unwrap();
    for (args, data, expected_codes) in [
        (
            visible.as_slice(),
            &full["data"],
            &["malformed_records"][..],
        ),
        (
            hidden.as_slice(),
            &Value::Null,
            &["malformed_records", "entry_hidden"][..],
        ),
        (missing.as_slice(), &Value::Null, &["malformed_records"][..]),
    ] {
        let result = fixture.json(args, 1);
        assert_eq!(result["incomplete"], true);
        assert_eq!(&result["data"], data);
        assert_eq!(codes(&result), expected_codes);
        let diagnostics = result["diagnostics"].as_array().unwrap();
        assert_eq!(diagnostics[0]["source"], path.to_str().unwrap());
        if let Some(hint) = diagnostics.get(1) {
            assert!(hint["message"].as_str().unwrap().contains("use --mode log"));
        }
    }
}

#[test]
fn partial_opencode_window_keeps_renderable_anchor_and_neighbors() {
    let fixture = Fixture::new();
    fixture.write_opencode();
    let path = fixture.root().join("data/opencode/opencode.db");
    let source = Connection::open(&path).unwrap();
    let insert =
        |seq: i64, data: &str| {
            source.execute(
            "INSERT INTO session_message(id,session_id,type,seq,time_created,time_updated,data)
             VALUES(?1, 'main', 'user', ?1, 1786356001000+1000*?1, 1786356001000+1000*?1, ?2)",
            rusqlite::params![seq, data],
        ).unwrap();
        };
    insert(
        2,
        &json!({"text":"private bad-timestamp marker", "time":{"created":i64::MAX}}).to_string(),
    );
    insert(3, &json!({"text":"renderable neighbor"}).to_string());
    let valid_anchor = ["read", "opencode:main", "--around-entry=0"];
    let invalid_anchor = ["read", "opencode:main", "--around-entry=1"];
    let complete = fixture.json(&valid_anchor, 2);
    assert_eq!(codes(&complete), ["fatal"]);
    assert_eq!(complete["diagnostics"][0]["message"], "invalid timestamp");
    insert(4, "private malformed marker");
    let expected = "[entry 0] 2026-08-10T10:00:01Z [user/message]\nopencode needle\n\n[entry 2] 2026-08-10T10:00:04Z [user/message]\nrenderable neighbor\n\n";
    for (args, has_page) in [(valid_anchor, true), (invalid_anchor, false)] {
        let partial = fixture.json(&args, 1);
        assert_eq!(partial["incomplete"], true);
        assert_eq!(codes(&partial), ["malformed_records", "read_render_failed"]);
        assert_eq!(
            partial["diagnostics"][0]["source"],
            format!("{}#session=main", path.display())
        );
        assert_eq!(
            partial["diagnostics"][0]["message"],
            "OpenCode session contains malformed message or part records"
        );
        assert_eq!(
            partial["diagnostics"][1]["message"],
            "Could not render entries in window: invalid timestamp"
        );
        let json = partial.to_string();
        assert!(!json.contains("private bad-timestamp marker"));
        assert!(!json.contains("private malformed marker"));
        if has_page {
            assert_eq!(partial["data"]["body"], expected);
            assert_eq!(partial["data"]["total_chars"], expected.chars().count());
        } else {
            assert_eq!(partial["data"], Value::Null);
        }
    }
    source
        .execute(
            "UPDATE session_v2 SET time_updated=?1 WHERE id='main'",
            [i64::MAX],
        )
        .unwrap();
    let partial = fixture.json(&valid_anchor, 1);
    assert_eq!(partial["incomplete"], true);
    assert_eq!(
        codes(&partial),
        [
            "malformed_records",
            "read_render_failed",
            "read_metadata_invalid"
        ]
    );
    assert_eq!(partial["data"]["body"], expected);
    assert_eq!(partial["data"]["first_ts"], "2026-08-10T10:00:00Z");
    assert_eq!(partial["data"].get("last_ts"), Some(&Value::Null));
}

#[test]
fn window_arguments_require_a_nonnegative_anchor_and_context() {
    let fixture = Fixture::new();
    for args in [
        &["--entry-context=1"][..],
        &["--around-entry=-1"][..],
        &["--around-entry=0", "--entry-context=-1"][..],
    ] {
        let result = fixture.run(&[&["read", "codex:sample"][..], args].concat());
        assert_eq!(result.status.code(), Some(2), "{result:?}");
        assert_eq!(result.stdout, b"");
        assert!(!fixture.root().join("index").exists());
    }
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
    fixture.write_claude("needle");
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
    fixture.write_claude("needle");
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

fn checkpoint_json(run: &dyn Fn(&[&str]) -> Vec<u8>, args: &[&str]) -> Value {
    let output = run(&[args, &["--format=json"]].concat());
    let response: Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(response["incomplete"], false);
    if args.starts_with(&["read"]) {
        assert_eq!(response["diagnostics"], json!([]));
    }
    response["data"].clone()
}

fn checkpoint_jump(run: &dyn Fn(&[&str]) -> Vec<u8>, expected: &[u64]) -> String {
    let mut args = search_args("needle");
    args.push("--with-locations");
    let result = checkpoint_json(run, &args);
    let hit = &result["results"][0];
    assert_eq!(hit["matches"], expected.len());
    assert_eq!(hit["snippet_locations"], json!(expected));
    let key = hit["ref"].as_str().unwrap();
    let entries = checkpoint_json(run, &["entries", key]);
    let indices: Vec<_> = entries["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|entry| entry["text"].as_str().unwrap().contains("needle"))
        .map(|entry| entry["index"].as_u64().unwrap())
        .collect();
    assert_eq!(indices, expected);
    let anchored = indices.last().unwrap().to_string();
    let page = checkpoint_json(run, &["read", key, "--around-entry", &anchored]);
    assert_eq!(page["mode"], "log");
    page["body"].as_str().unwrap().into()
}

fn assert_appended_checkpoint_entries(run: &dyn Fn(&[&str]) -> Vec<u8>, key: &str) {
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
            json!([0, "Earlier nonmatching message"]),
            json!([1, "Original café needle"]),
            json!([2, "Second reply needle"]),
            json!([3, "appended 🐌 needle"]),
            json!([4, "raw tool result"])
        ]
    );
}

#[test]
fn search_ref_reads_appended_entries_before_the_writer_releases_the_index() {
    use std::io::Write;

    let fixture = Fixture::new();
    fixture.json(&["index", "--agent=codex"], 0);
    let lock = fs::File::open(fixture.root().join("index/writer.lock")).unwrap();
    lock.try_lock().unwrap();
    fixture.write("Original café needle");
    let path = fixture.root().join("codex/sessions/sample.jsonl");
    let earlier = json!({"type":"response_item","timestamp":"2026-10-25T00:20:00Z","payload":{"type":"message","role":"user","content":"Earlier nonmatching message"}});
    let initial = fs::read_to_string(&path)
        .unwrap()
        .replacen('\n', &format!("\n{earlier}\n"), 1)
        .replace("Second reply", "Second reply needle");
    fs::write(&path, initial.trim_end_matches('\n')).unwrap();
    let run = |args: &[&str]| run_with_writer_held(&fixture, args);
    let cold = checkpoint_jump(&run, &[1, 2]);
    let indexed_zone = "[entry 1] 2026-10-25T00:30:00Z [user/message]\nOriginal café needle\n\n[entry 2] 2026-10-25T00:40:00Z [assistant/message]\nSecond reply needle\n\n";
    let earlier_text =
        "[entry 0] 2026-10-25T00:20:00Z [user/message]\nEarlier nonmatching message\n\n";
    assert_eq!(cold, format!("{earlier_text}{indexed_zone}"));
    drop(lock);
    fixture.json(&["index", "--agent=codex"], 0);
    let lock = fs::File::open(fixture.root().join("index/writer.lock")).unwrap();
    lock.lock().unwrap();
    assert_eq!(checkpoint_jump(&run, &[1, 2]), cold);
    let before = fixture.json(&["read", "codex:sample", "--mode", "log"], 0);
    let prefix = before["data"]["total_chars"].as_u64().unwrap();
    let mut transcript = fs::OpenOptions::new().append(true).open(path).unwrap();
    writeln!(transcript).unwrap();
    for record in [
        json!({"type":"response_item","timestamp":"2026-10-25T00:50:00Z","payload":{"type":"message","role":"assistant","content":"appended 🐌 needle"}}),
        json!({"type":"response_item","timestamp":"2026-10-25T00:51:00Z","payload":{"type":"function_call_output","call_id":"c1","output":"raw tool result"}}),
    ] {
        writeln!(transcript, "{record}").unwrap();
    }

    let appended_message =
        "[entry 3] 2026-10-25T00:50:00Z [assistant/message]\nappended 🐌 needle\n\n";
    assert_eq!(
        checkpoint_jump(&run, &[1, 2, 3]),
        format!(
            "{indexed_zone}{appended_message}[entry 4] 2026-10-25T00:51:00Z [function_call_output/tool]\nraw tool result\n\n"
        )
    );
    let seam = checkpoint_json(
        &run,
        &[
            "read",
            "codex:sample",
            "--around-entry=2",
            "--entry-context=1",
        ],
    );
    assert_eq!(seam["body"], format!("{indexed_zone}{appended_message}"));
    let refs = run(&[
        "search",
        "--refs-only",
        "--with-locations",
        "--agent=codex",
        "--scope=all",
        "appended 🐌 needle",
    ]);
    let key = std::str::from_utf8(&refs).unwrap().trim();
    assert_eq!(key, "codex:sample");

    let suffix = "2026-10-25T00:50:00Z [assistant/message]\nappended 🐌 needle\n\n2026-10-25T00:51:00Z [function_call_output/tool]\nraw tool result\n\n";
    let split = suffix.chars().position(|ch| ch == '🐌').unwrap() + 1;
    let page = |offset: u64, limit: usize| {
        checkpoint_json(
            &run,
            &[
                "read",
                key,
                "--mode=log",
                "--agent=codex",
                "--app=unrelated",
                "--scope=current",
                "--kind=meta",
                "--offset",
                &offset.to_string(),
                "--max-chars",
                &limit.to_string(),
            ],
        )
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

    assert_appended_checkpoint_entries(&run, key);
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

    fixture.write_claude("persisted claude match");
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
