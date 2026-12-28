use serde_json::{Value, json};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    process::{Command, Output, Stdio},
};
use tempfile::TempDir;

const COMPACT: &[u8] = b"search_coverage: Compact coverage: reasoning is not searched, and only the last 2 KB of each tool result is searched; run `slimetrail index --coverage full` to search everything\n";

struct Fixture(TempDir);

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        fs::create_dir_all(temp.path().join("codex/sessions")).unwrap();
        Self(temp)
    }

    fn make_claude_unreadable(&self) {
        let claude = self.0.path().join(".claude");
        fs::create_dir_all(&claude).unwrap();
        fs::write(claude.join("projects"), "not a directory").unwrap();
    }

    fn session(&self, id: &str, title: Option<&str>, cwd: Option<&str>, entries: &[(&str, &str)]) {
        let records = std::iter::once(json!({"type":"session_meta","payload":{"id":id,"cwd":cwd}}))
            .chain(entries.iter().map(|(role, text)| {
                json!({"type":"response_item","payload":{"type":"message","role":role,"content":text}})
            }))
            .map(|record| record.to_string() + "\n")
            .collect::<String>();
        let path = self.0.path().join("codex/sessions");
        let filename = format!("{}.jsonl", fs::read_dir(&path).unwrap().count());
        fs::write(path.join(filename), records).unwrap();
        if let Some(title) = title {
            let mut index = OpenOptions::new()
                .create(true)
                .append(true)
                .open(self.0.path().join("codex/session_index.jsonl"))
                .unwrap();
            writeln!(index, "{}", json!({"id":id,"thread_name":title})).unwrap();
        }
    }

    fn timed(&self, id: &str, timestamp: &str, text: &str) {
        let records = [
            json!({"type":"session_meta","payload":{"id":id}}),
            json!({"timestamp":timestamp,"type":"response_item","payload":{"type":"message","role":"user","content":text}}),
        ]
        .map(|record| record.to_string() + "\n")
        .concat();
        let path = self.0.path().join("codex/sessions");
        let filename = format!("{}.jsonl", fs::read_dir(&path).unwrap().count());
        fs::write(path.join(filename), records).unwrap();
    }

    fn slimetrail(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_slimetrail"));
        command
            .env_clear()
            .env("HOME", self.0.path())
            .env("CODEX_HOME", self.0.path().join("codex"))
            .env("TZ", "UTC")
            .arg("--index-dir")
            .arg(self.0.path().join("index"));
        command
    }

    fn command(&self) -> Command {
        let mut command = self.slimetrail();
        command.args(["search", "needle", "--agent=codex", "--scope", "all"]);
        command
    }

    fn closed_pipe(&self, args: &[&str]) -> Output {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        self.command()
            .args(args)
            .stdout(writer)
            .stderr(Stdio::piped())
            .output()
            .unwrap()
    }

    fn run(&self, args: &[&str], code: i32) -> Output {
        let output = self.command().args(args).output().unwrap();
        assert_eq!(output.status.code(), Some(code), "{output:?}");
        output
    }
}

#[test]
fn search_text_groups_ranked_sessions_with_unicode_labels_and_exact_references() {
    let fixture = Fixture::new();
    fixture.session("a-second", None, None, &[("assistant", "needle")]);
    fixture.session(
        "z-first-long-reference-0123456789",
        Some("needle café 🐌"),
        Some("/work/日本語"),
        &[("user", "A needle in café 🐌")],
    );
    let output = fixture.run(&[], 0);
    assert_eq!(output.stderr, COMPACT);
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        concat!(
            "Ref: codex:z-first-long-reference-0123456789\n",
            "Title: needle café 🐌\nCwd: /work/日本語\n",
            "Occurrences: 2 | Score: 8\n",
            "  [title] needle café 🐌\n  [user/message] A needle in café 🐌\n\n",
            "Ref: codex:a-second\nOccurrences: 1 | Score: 3\n",
            "  [assistant/message] needle\n",
            "\nReturned sessions: 2\n",
        )
    );
    let json: Value =
        serde_json::from_slice(&fixture.run(&["--format", "json"], 0).stdout).unwrap();
    assert_eq!(json["version"], 1);
    assert_eq!(json["incomplete"], false);
    assert_eq!(json["diagnostics"][0]["code"], "search_coverage");
    assert_eq!(json["diagnostics"].as_array().unwrap().len(), 1);
    assert_eq!(json["data"]["count"], 2);
    assert_eq!(
        json["data"]["results"][0]["ref"],
        "codex:z-first-long-reference-0123456789"
    );
    assert_eq!(json["data"]["results"][1]["ref"], "codex:a-second");
    assert_eq!(json["data"]["results"][1]["title"], Value::Null);
    assert_eq!(json["data"]["results"][1]["cwd"], Value::Null);
}

#[test]
fn search_text_respects_result_and_snippet_limits_and_context() {
    let fixture = Fixture::new();
    fixture.session(
        "first",
        None,
        None,
        &[("assistant", "é🐌needle日本 needle")],
    );
    fixture.session("second", None, None, &[("assistant", "needle")]);
    let output = fixture.run(&["--max-results", "1", "--max-snippets", "0"], 0);
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "Ref: codex:first\nOccurrences: 2 | Score: 6\n\nReturned sessions: 1\n"
    );
    let output = fixture.run(
        &[
            "--max-results",
            "1",
            "--max-snippets",
            "1",
            "--context",
            "1",
        ],
        0,
    );
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        concat!(
            "Ref: codex:first\nOccurrences: 2 | Score: 6\n",
            "  [assistant/message] …🐌needle日…\n",
            "\nReturned sessions: 1\n",
        )
    );
}

#[test]
fn search_locations_keep_title_and_entry_snippets_aligned_without_changing_refs() {
    let fixture = Fixture::new();
    fixture.session("other", None, None, &[("assistant", "needle")]);
    fixture.session(
        "sample",
        Some("needle title"),
        None,
        &[("assistant", "unmatched"), ("user", "needle needle")],
    );
    let output = fixture.run(
        &["--with-locations", "--max-results=1", "--max-snippets=2"],
        0,
    );
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        concat!(
            "Ref: codex:sample\nTitle: needle title\nOccurrences: 3 | Score: 11\n",
            "  [title] needle title\n  [entry 1] [user/message] needle needle\n",
            "\nReturned sessions: 1\n",
        )
    );
    let output = fixture.run(&["--with-locations", "--max-results=1", "--refs-only"], 0);
    assert_eq!(output.stdout, b"codex:sample\n");
    for (args, expected) in [
        (&[][..], None),
        (&["--with-locations"][..], Some(json!([null, 1, 1]))),
        (
            &["--with-locations", "--max-snippets=0"][..],
            Some(json!([])),
        ),
    ] {
        let output = fixture.run(&[&["--format=json"][..], args].concat(), 0);
        assert_eq!(output.stderr, COMPACT);
        let json: Value = serde_json::from_slice(&output.stdout).unwrap();
        let hit = &json["data"]["results"][0];
        assert_eq!(hit["ref"], "codex:sample");
        assert_eq!(hit.get("snippet_locations"), expected.as_ref());
        if let Some(locations) = expected {
            assert_eq!(
                hit["snippets"].as_array().unwrap().len(),
                locations.as_array().unwrap().len()
            );
        }
    }
}

#[test]
fn search_text_distinguishes_complete_and_incomplete_empty_results() {
    let fixture = Fixture::new();
    let complete = fixture.run(&[], 0);
    assert_eq!(complete.stdout, b"No matches.\n");
    assert_eq!(complete.stderr, COMPACT);
    fixture.make_claude_unreadable();
    let partial = fixture.run(&["--agent=claude"], 1);
    assert_eq!(
        partial.stdout,
        b"No matches in available sources (search incomplete).\n"
    );
    let json_output = fixture.run(&["--agent=claude", "--format", "json"], 1);
    assert_eq!(partial.stderr, json_output.stderr);
    let json: Value = serde_json::from_slice(&json_output.stdout).unwrap();
    assert_eq!(json["incomplete"], true);
    assert_eq!(json["data"]["count"], 0);
    assert_eq!(json["diagnostics"][0]["agent"], "claude");
}

#[test]
fn search_text_marks_nonempty_partial_coverage_and_preserves_diagnostics() {
    let fixture = Fixture::new();
    fixture.session("sample", None, None, &[("assistant", "needle")]);
    fixture.make_claude_unreadable();
    let partial = fixture.run(&["--agent=claude"], 1);
    assert_eq!(
        String::from_utf8(partial.stdout).unwrap(),
        concat!(
            "Ref: codex:sample\n",
            "Occurrences: 1 | Score: 3\n  [assistant/message] needle\n",
            "\nReturned sessions: 1 (search incomplete)\n",
        )
    );
    let json_output = fixture.run(&["--agent=claude", "--format", "json"], 1);
    assert_eq!(partial.stderr, json_output.stderr);
    let json: Value = serde_json::from_slice(&json_output.stdout).unwrap();
    assert_eq!(json["incomplete"], true);
    assert_eq!(json["data"]["count"], 1);
    assert_eq!(json["diagnostics"][0]["agent"], "claude");
}

#[test]
fn search_text_escapes_terminal_controls_while_json_preserves_source_values() {
    let fixture = Fixture::new();
    let id = "unsafe\u{1b}[2J\r\n\t\u{7}\u{8}\u{7f}\u{9b}\u{202e}";
    let title = "café\u{1b}]0;title\u{7} needle";
    let cwd = "/work/\r\n\u{2066}日本語";
    let text = "needle\u{1b}[31m\u{0}\u{9b}0m\u{202e}🐌";
    fixture.session(id, Some(title), Some(cwd), &[("assistant", text)]);
    let output = fixture.run(&[], 0);
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        concat!(
            "Ref: codex:unsafe\\u{1b}[2J\\r\\n\\t\\u{7}\\u{8}\\u{7f}\\u{9b}\\u{202e}\n",
            "Title: café\\u{1b}]0;title\\u{7} needle\n",
            "Cwd: /work/\\r\\n\\u{2066}日本語\n",
            "Occurrences: 2 | Score: 8\n",
            "  [title] café\\u{1b}]0;title\\u{7} needle\n",
            "  [assistant/message] needle\\u{1b}[31m\\u{0}\\u{9b}0m\\u{202e}🐌\n",
            "\nReturned sessions: 1\n",
        )
    );
    let json: Value =
        serde_json::from_slice(&fixture.run(&["--format", "json"], 0).stdout).unwrap();
    let hit = &json["data"]["results"][0];
    assert_eq!(hit["ref"], format!("codex:{id}"));
    assert_eq!(hit["title"], title);
    assert_eq!(hit["cwd"], cwd);
    assert_eq!(
        hit["snippets"],
        json!([
            format!("[title] {title}"),
            format!("[assistant/message] {text}")
        ])
    );
}

#[test]
fn search_text_refs_only_prints_one_ref_per_line() {
    let fixture = Fixture::new();
    let empty = fixture.run(&["-l"], 0);
    assert_eq!(empty.stdout, b"");
    assert_eq!(empty.stderr, fixture.run(&[], 0).stderr);
    fixture.session("a-second", None, None, &[("assistant", "needle")]);
    fixture.session("z-first", Some("needle"), None, &[("user", "a needle")]);
    let output = fixture.run(&["-l"], 0);
    assert_eq!(output.stdout, b"codex:z-first\ncodex:a-second\n");
    assert_eq!(output.stderr, fixture.run(&[], 0).stderr);
    assert_eq!(fixture.run(&["--refs-only"], 0).stdout, output.stdout);
    let capped = fixture.run(&["-l", "--max-results", "1"], 0);
    assert_eq!(capped.stdout, b"codex:z-first\n");
    fixture.make_claude_unreadable();
    let partial = fixture.run(&["-l", "--agent=claude"], 1);
    assert_eq!(partial.stdout, output.stdout);
    assert_eq!(partial.stderr, fixture.run(&["--agent=claude"], 1).stderr);
    assert_ne!(partial.stderr, b"");
}

#[test]
fn search_text_refs_only_escapes_terminal_controls_like_the_full_renderer() {
    let fixture = Fixture::new();
    let id = "unsafe\u{1b}[2J\r\n\t\u{7}\u{8}\u{7f}\u{9b}\u{202e}";
    fixture.session(id, None, None, &[("assistant", "needle")]);
    let refs = String::from_utf8(fixture.run(&["-l"], 0).stdout).unwrap();
    let full = String::from_utf8(fixture.run(&[], 0).stdout).unwrap();
    let escaped = full
        .lines()
        .find_map(|line| line.strip_prefix("Ref: "))
        .unwrap();
    assert_eq!(
        refs,
        "codex:unsafe\\u{1b}[2J\\r\\n\\t\\u{7}\\u{8}\\u{7f}\\u{9b}\\u{202e}\n"
    );
    assert_eq!(refs, format!("{escaped}\n"));
}

#[test]
fn search_text_handles_a_closed_stdout_pipe_quietly() {
    let fixture = Fixture::new();
    fixture.session("sample", None, None, &[("assistant", "needle")]);
    for args in [&[][..], &["--with-locations"][..]] {
        let output = fixture.closed_pipe(args);
        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stderr, COMPACT);
    }
}

#[test]
fn search_text_streams_newest_first_with_update_times_by_default() {
    let fixture = Fixture::new();
    fixture.timed("older", "2026-01-01T00:00:00Z", "needle needle needle");
    fixture.timed("newer", "2026-03-01T12:30:00Z", "needle");
    let output = fixture.run(&["--max-snippets", "0"], 0);
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        concat!(
            "Ref: codex:newer\nTitle: needle\nUpdated: 2026-03-01T12:30:00Z\n",
            "Occurrences: 1 | Score: 3\n\n",
            "Ref: codex:older\nTitle: needle needle needle\nUpdated: 2026-01-01T00:00:00Z\n",
            "Occurrences: 3 | Score: 9\n",
            "\nReturned sessions: 2\n",
        )
    );
}

#[test]
fn search_text_refs_and_json_pick_their_default_order_and_honor_sort() {
    let fixture = Fixture::new();
    fixture.timed("older", "2026-01-01T00:00:00Z", "needle needle needle");
    fixture.timed("newer", "2026-03-01T12:30:00Z", "needle");
    let ranked = fixture.run(&["-l", "--sort", "score"], 0);
    assert_eq!(ranked.stdout, b"codex:older\ncodex:newer\n");
    assert_eq!(
        fixture.run(&["-l"], 0).stdout,
        b"codex:newer\ncodex:older\n"
    );
    let refs = |args: &[&str]| -> (Value, Vec<Value>) {
        let json: Value = serde_json::from_slice(&fixture.run(args, 0).stdout).unwrap();
        let refs = json["data"]["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|hit| hit["ref"].clone())
            .collect();
        (json["data"]["sort"].clone(), refs)
    };
    assert_eq!(
        refs(&["--format", "json"]),
        (
            json!("score"),
            vec![json!("codex:older"), json!("codex:newer")]
        )
    );
    assert_eq!(
        refs(&["--format", "json", "--sort", "recent"]),
        (
            json!("recent"),
            vec![json!("codex:newer"), json!("codex:older")]
        )
    );
}

#[test]
fn search_text_refs_on_a_closed_pipe_exit_cleanly_even_when_incomplete() {
    let fixture = Fixture::new();
    fixture.session("sample", None, None, &[("assistant", "needle")]);
    let indexed = fixture
        .slimetrail()
        .args(["index", "--agent=codex"])
        .output()
        .unwrap();
    assert!(indexed.status.success(), "{indexed:?}");
    fixture.make_claude_unreadable();
    let incomplete = fixture.run(&["-l", "--agent=claude"], 1);
    let output = fixture.closed_pipe(&["-l", "--agent=claude"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(output.stderr, incomplete.stderr);
}
