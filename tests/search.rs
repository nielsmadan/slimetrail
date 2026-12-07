#[allow(dead_code)]
mod query_support;
#[allow(dead_code)]
mod support;
use query_support::*;
use serde_json::json;
use slimetrail::*;
use std::{
    collections::BTreeSet,
    fs,
    io::Write as _,
    time::{Duration, SystemTime},
};

#[test]
fn snippet_locations_align_with_occurrences_in_live_and_indexed_searches() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    claude(
        &ctx,
        "located",
        Some("needle title"),
        None,
        &[
            event("user", "nonmatching first entry", None),
            event("assistant", "needle twice: needle", None),
            event("user", "another needle", None),
        ],
    );
    let mut opt = options("needle");
    opt.max_snippets = 4;
    let run = |options: &SearchOptions| {
        search(&ctx, options, &RefreshOptions::QUERY)
            .unwrap()
            .data
            .unwrap()
    };
    let default = run(&opt);
    assert_eq!(default.results[0].snippet_locations, None);
    assert!(
        serde_json::to_value(&default.results[0])
            .unwrap()
            .get("snippet_locations")
            .is_none()
    );

    opt.with_locations = true;
    let live = run(&opt);
    assert_eq!(live.results[0].snippets, default.results[0].snippets);
    assert_eq!(
        live.results[0].snippet_locations,
        Some(vec![None, Some(1), Some(1), Some(2)])
    );
    refresh(&ctx, &opt.filter.agents, &RefreshOptions::FULL).unwrap();
    assert_eq!(run(&opt), live);
    opt.regex = true;
    assert_eq!(run(&opt), live);
    opt.max_snippets = 0;
    let capped = run(&opt);
    assert_eq!(capped.results[0].matches, 4);
    assert_eq!(capped.results[0].snippets, [] as [String; 0]);
    assert_eq!(capped.results[0].snippet_locations, Some(vec![]));
}

#[test]
fn indexed_literals_equal_independent_scalar_matcher() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let texts = [
        "ABC abc abab a.b a*b a?b \"quoted\" 100% under_score /a/b c:\\path",
        "ſearch \u{212a}elvin Σ σ ς café CAFÉ",
        "prefix\0needle suffix",
        "no matches",
        "aaa aaaa",
        "naïve 🐌 🐌🐌",
    ];
    for (i, text) in texts.iter().enumerate() {
        claude(
            &ctx,
            &format!("s{i}"),
            None,
            None,
            &[event("user", text, None)],
        );
    }
    refresh(
        &ctx,
        &BTreeSet::from([Agent::Claude]),
        &RefreshOptions::FULL,
    )
    .unwrap();
    for query in [
        "a",
        "ab",
        "abc",
        "a.b",
        "a*b",
        "a?b",
        "\"quoted\"",
        "100%",
        "under_score",
        "/a/b",
        "c:\\path",
        "search",
        "kelvin",
        "σ",
        "café",
        "needle",
        "\0needle",
        "aaa",
        "🐌",
        "İ",
        "missing",
    ] {
        for sensitive in [false, true] {
            let mut opt = options(query);
            opt.case_mode = case_mode(sensitive);
            let expected: std::collections::BTreeMap<_, _> = texts
                .iter()
                .enumerate()
                .filter_map(|(i, text)| {
                    let count = brute(text, query, sensitive);
                    (count > 0).then_some((format!("s{i}"), count))
                })
                .collect();
            assert_eq!(
                session_matches(&ctx, &opt),
                expected,
                "{query:?}, case_sensitive={sensitive}"
            );
        }
    }
}

#[test]
fn multi_pattern_matches_cover_cold_indexed_and_appended_entries() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let mut opt = options("alpha");
    opt.patterns.more_patterns.push("berry".into());
    let mut expected = [("first".into(), 1), ("second".into(), 2)].into();
    let paths = [
        ("first", "alpha"),
        ("second", "berry berry"),
        ("short", "only ab"),
        ("miss", "unrelated"),
    ]
    .map(|(id, text)| {
        claude(
            &ctx,
            id,
            None,
            None,
            &[event("user", text, Some("2026-11-10T00:00:00Z"))],
        )
    });
    assert_eq!(session_matches(&ctx, &opt), expected);
    refresh(&ctx, &opt.filter.agents, &RefreshOptions::FULL).unwrap();
    assert_eq!(session_matches(&ctx, &opt), expected);
    opt.patterns.more_patterns[0] = "ab".into();
    assert_eq!(
        session_matches(&ctx, &opt),
        [("first".into(), 1), ("short".into(), 1)].into()
    );
    opt.patterns.more_patterns[0] = "berry".into();
    let lock = fs::File::open(ctx.index_dir.join("writer.lock")).unwrap();
    lock.lock().unwrap();
    let mut transcript = fs::OpenOptions::new().append(true).open(&paths[1]).unwrap();
    writeln!(
        transcript,
        "{}",
        event("assistant", "berry", Some("2026-11-10T00:01:00Z"))
    )
    .unwrap();
    expected.insert("second".into(), 3);
    assert_eq!(session_matches(&ctx, &opt), expected);
    drop(lock);
    refresh(&ctx, &opt.filter.agents, &RefreshOptions::FULL).unwrap();
    assert_eq!(session_matches(&ctx, &opt), expected);
}

#[test]
fn indexed_multi_pattern_matches_equal_independent_scalar_matcher() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let texts = word_texts(&ctx);
    refresh(
        &ctx,
        &BTreeSet::from([Agent::Claude]),
        &RefreshOptions::FULL,
    )
    .unwrap();
    for (first, rest) in [
        ("a.b", &["\"quoted\""][..]),
        ("kelvin", &["search"]),
        ("aaa", &["aa", "----"]),
        ("needle", &["ab"]),
        ("café", &["🐌"]),
        ("needle", &["\0needle"]),
    ] {
        let queries = [&[first][..], rest].concat();
        for sensitive in [false, true] {
            let mut opt = options(first);
            opt.patterns.more_patterns = rest.iter().map(|term| (*term).into()).collect();
            opt.case_mode = case_mode(sensitive);
            let expected = texts
                .iter()
                .enumerate()
                .filter_map(|(i, text)| {
                    let count = count_matches(text, &queries, sensitive, false);
                    (count > 0).then_some((format!("s{i}"), count))
                })
                .collect();
            assert_eq!(session_matches(&ctx, &opt), expected, "{queries:?}");
        }
    }
}

#[test]
fn all_match_combines_separate_entries_and_overlapping_patterns() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let start = Some("2026-11-10T00:00:00Z");
    let prefix = claude(&ctx, "prefix", None, None, &[event("user", "alpha", start)]);
    claude(
        &ctx,
        "both",
        None,
        None,
        &[
            event("user", "alpha", start),
            event("assistant", "berry", start),
        ],
    );
    claude(
        &ctx,
        "overlap",
        None,
        None,
        &[event("user", "retry", start)],
    );
    let mut opt = options("alpha");
    opt.patterns.more_patterns.push("berry".into());
    opt.patterns.all_match = true;
    for warm in [false, true] {
        if warm {
            refresh(&ctx, &opt.filter.agents, &RefreshOptions::FULL).unwrap();
        }
        assert_eq!(session_matches(&ctx, &opt), [("both".into(), 2)].into());
    }
    let mut overlap = options("retry");
    overlap.patterns.more_patterns.push("try".into());
    overlap.patterns.all_match = true;
    assert_eq!(
        session_matches(&ctx, &overlap),
        [("overlap".into(), 1)].into()
    );
    let lock = fs::File::open(ctx.index_dir.join("writer.lock")).unwrap();
    lock.lock().unwrap();
    append_message(&prefix, "berry", "2026-11-10T00:01:00Z");
    assert_eq!(
        session_matches(&ctx, &opt),
        [("both".into(), 2), ("prefix".into(), 2)].into()
    );
}

#[test]
fn whole_word_boundaries_apply_to_presence_and_exclusion() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    for (id, text) in [
        ("partial-positive", "alpha xberry"),
        ("partial-negative", "alpha berry denyish"),
        ("excluded", "alpha berry deny"),
    ] {
        claude(&ctx, id, None, None, &[event("user", text, None)]);
    }
    let mut opt = options("alpha");
    opt.whole_word = true;
    opt.patterns.more_patterns.push("berry".into());
    opt.patterns.not_patterns.push("deny".into());
    opt.patterns.all_match = true;
    for warm in [false, true] {
        if warm {
            refresh(&ctx, &opt.filter.agents, &RefreshOptions::FULL).unwrap();
        }
        assert_eq!(
            session_matches(&ctx, &opt),
            [("partial-negative".into(), 2)].into()
        );
    }
}

fn append_message(path: &std::path::Path, text: &str, time: &str) {
    let mut transcript = fs::OpenOptions::new().append(true).open(path).unwrap();
    writeln!(transcript, "{}", event("user", text, Some(time))).unwrap();
}

#[test]
fn negatives_only_exclude_searchable_entries_and_native_titles() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let now = "2026-11-10T00:01:00Z";
    let later = Some(now);
    let before = Some("2026-11-10T00:00:00Z");
    let positive = event("user", "alpha", later);
    for (id, title, tail) in [
        ("clean", None, event("user", "other", later)),
        ("title", Some("rollback"), event("user", "other", later)),
        ("role", None, event("assistant", "rollback", later)),
        ("date", None, event("user", "rollback", before)),
        (
            "kind",
            None,
            json!({"type":"user","timestamp":now,"message":{"content":[{"type":"tool_result","content":"rollback"}]}}),
        ),
    ] {
        claude(&ctx, id, title, None, &[positive.clone(), tail]);
    }
    claude(
        &ctx,
        "negative-only",
        None,
        None,
        &[event("user", "rollback", later)],
    );
    let mut opt = options("alpha");
    opt.patterns.not_patterns.push("rollback".into());
    for warm in [false, true] {
        if warm {
            refresh(&ctx, &opt.filter.agents, &RefreshOptions::FULL).unwrap();
        }
        for (entry_filter, kinds, expected) in [
            (EntryFilter::default(), BTreeSet::new(), &["clean"][..]),
            (
                EntryFilter {
                    roles: ["user".into()].into(),
                    ..EntryFilter::default()
                },
                BTreeSet::new(),
                &["clean", "role", "title"],
            ),
            (
                EntryFilter {
                    since: Some(ts(now)),
                    ..EntryFilter::default()
                },
                BTreeSet::new(),
                &["clean", "date", "title"],
            ),
            (
                EntryFilter::default(),
                [Kind::Message].into(),
                &["clean", "kind"],
            ),
        ] {
            opt.entry_filter = entry_filter;
            opt.filter.kinds = kinds;
            assert_eq!(
                session_matches(&ctx, &opt),
                expected.iter().map(|id| ((*id).to_owned(), 1)).collect()
            );
        }
    }
}

#[test]
fn exclusion_precedes_the_recent_limit_on_cold_and_indexed_paths() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let old = Some("2026-11-10T00:00:00Z");
    let recent = Some("2026-11-10T00:01:00Z");
    claude(
        &ctx,
        "keep",
        None,
        None,
        &[event("user", "alpha alpha", old)],
    );
    claude(
        &ctx,
        "drop",
        None,
        None,
        &[
            event("user", "alpha", recent),
            event("assistant", "rollback ci", recent),
        ],
    );
    let mut opt = options("alpha");
    opt.sort = Sort::Recent;
    opt.max_results = 1;
    for warm in [false, true] {
        if warm {
            refresh(&ctx, &opt.filter.agents, &RefreshOptions::FULL).unwrap();
        }
        for term in ["rollback", "ci"] {
            opt.patterns.not_patterns = vec![term.into()];
            assert_eq!(session_matches(&ctx, &opt), [("keep".into(), 2)].into());
        }
    }
}

#[test]
fn exclusions_merge_the_indexed_prefix_with_the_live_tail_in_either_direction() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let start = Some("2026-11-10T00:00:00Z");
    let later = "2026-11-10T00:01:00Z";
    let paths = [
        ("indexed-exclusion", "rollback ci"),
        ("live-exclusion", "alpha"),
        ("eligible", "unrelated"),
    ]
    .map(|(id, text)| claude(&ctx, id, None, None, &[event("user", text, start)]));
    let mut opt = options("alpha");
    refresh(&ctx, &opt.filter.agents, &RefreshOptions::FULL).unwrap();
    let lock = fs::File::open(ctx.index_dir.join("writer.lock")).unwrap();
    lock.lock().unwrap();
    for (path, text) in paths.iter().zip(["alpha", "rollback ci", "alpha"]) {
        append_message(path, text, later);
    }
    for term in ["rollback", "ci"] {
        opt.patterns.not_patterns = vec![term.into()];
        assert_eq!(session_matches(&ctx, &opt), [("eligible".into(), 1)].into());
    }
}

#[test]
fn uncapped_totals_combine_complete_cold_and_indexed_sessions_once() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let now = "2026-11-10T00:00:00Z";
    let start = Some(now);
    claude(
        &ctx,
        "indexed",
        None,
        None,
        &[
            event("user", "alpha", start),
            json!({"type":"user","timestamp":now,"message":{"content":[{"type":"tool_result","content":"berry"}]}}),
        ],
    );
    let append = claude(&ctx, "append", None, None, &[event("user", "alpha", start)]);
    let mut opt = options("alpha");
    opt.mode = SearchMode::Count;
    opt.max_results = 1;
    opt.patterns.more_patterns.push("berry".into());
    opt.patterns.all_match = true;
    opt.patterns.not_patterns.push("rollback".into());
    opt.entry_filter.roles.insert("user".into());
    refresh(&ctx, &opt.filter.agents, &RefreshOptions::FULL).unwrap();
    let lock = fs::File::open(ctx.index_dir.join("writer.lock")).unwrap();
    lock.lock().unwrap();
    append_message(&append, "berry", "2026-11-10T00:01:00Z");
    for (id, body) in [
        ("cold-1", "alpha berry"),
        ("cold-2", "alpha alpha berry"),
        ("cold-3", "berry alpha"),
        ("excluded", "alpha berry rollback"),
    ] {
        claude(&ctx, id, None, None, &[event("user", body, start)]);
    }
    claude(
        &ctx,
        "role-filtered",
        None,
        None,
        &[
            event("user", "alpha", start),
            event("assistant", "berry", start),
        ],
    );
    let result = search_each(&ctx, &opt, &RefreshOptions::QUERY, &mut |_| {
        panic!("count mode must not emit a hit")
    })
    .unwrap()
    .data
    .unwrap();
    assert_eq!(result.count, 0);
    assert_eq!(
        result.total,
        Some(SearchTotal {
            sessions: 5,
            matches: 11,
            by_kind: [("message".into(), 10), ("tool".into(), 1)].into(),
        })
    );
}

fn brute(text: &str, query: &str, sensitive: bool) -> u64 {
    count_matches(text, &[query], sensitive, false)
}

fn brute_word(text: &str, query: &str, sensitive: bool) -> u64 {
    count_matches(text, &[query], sensitive, true)
}

fn count_matches(text: &str, queries: &[&str], sensitive: bool, word: bool) -> u64 {
    fn fold(c: char) -> char {
        match c {
            'İ' => 'İ',
            'ſ' => 's',
            '\u{212a}' => 'k',
            'Σ' | 'ς' => 'σ',
            _ => c.to_lowercase().next().unwrap(),
        }
    }
    let convert = |s: &str| {
        s.chars()
            .map(|c| if sensitive { c } else { fold(c) })
            .collect::<Vec<_>>()
    };
    let word_char = regex::Regex::new(r"\w").unwrap();
    let is_word = |c: Option<&char>| c.is_some_and(|c| word_char.is_match(&c.to_string()));
    let original = text.chars().collect::<Vec<_>>();
    let text = convert(text);
    let queries: Vec<_> = queries.iter().map(|query| convert(query)).collect();
    let mut position = 0;
    let mut count = 0;
    while position < text.len() {
        if let Some(end) = queries.iter().find_map(|query| {
            let end = position + query.len();
            (text.get(position..end) == Some(query)
                && (!word
                    || (!is_word(position.checked_sub(1).and_then(|i| original.get(i)))
                        && !is_word(original.get(end)))))
            .then_some(end)
        }) {
            count += 1;
            position = end;
        } else {
            position += 1;
        }
    }
    count
}

fn session_matches(ctx: &Context, opt: &SearchOptions) -> std::collections::BTreeMap<String, u64> {
    search(ctx, opt, &RefreshOptions::QUERY)
        .unwrap()
        .data
        .unwrap()
        .results
        .into_iter()
        .map(|h| (h.session.key.id, h.matches))
        .collect()
}

fn word_texts(ctx: &Context) -> [&'static str; 7] {
    let texts = [
        "ABC abc abab a.b a*b \"quoted\" 100% under_score /a/b c:\\path",
        "ſearch \u{212a}elvin Σ σ ς café CAFÉ cafés",
        "prefix\0needle suffix needle2 needle_x 2needle NEEDLE",
        "x---- a.ba.b aaa aaaa aa",
        "naïve 🐌needle🐌 🐌 use Result<T> here Result<T>x",
        "no matches",
        "\"quoted\"x x\"quoted\" 100%5 a/a/b /a/b/ --- ---",
    ];
    for (i, text) in texts.iter().enumerate() {
        claude(
            ctx,
            &format!("s{i}"),
            None,
            None,
            &[event("user", text, None)],
        );
    }
    texts
}

#[test]
fn word_literals_equal_independent_matcher() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let texts = word_texts(&ctx);
    for query in [
        "\"quoted\"",
        "/a/b",
        "100%",
        "a.b",
        "Result<T>",
        "---",
        "needle",
        "kelvin",
        "aa",
        "abc",
        "search",
        "café",
        "naïve",
        "σ",
        "🐌",
        "under_score",
    ] {
        for sensitive in [false, true] {
            let mut opt = options(query);
            opt.case_mode = case_mode(sensitive);
            opt.whole_word = true;
            let expected: std::collections::BTreeMap<_, _> = texts
                .iter()
                .enumerate()
                .filter_map(|(i, text)| {
                    let count = brute_word(text, query, sensitive);
                    (count > 0).then_some((format!("s{i}"), count))
                })
                .collect();
            assert_eq!(
                session_matches(&ctx, &opt),
                expected,
                "{query:?}, case_sensitive={sensitive}"
            );
        }
    }
}

#[test]
fn word_oracle_retries_after_a_rejected_candidate() {
    assert_eq!(brute_word("x----", "---", true), 1);
}

#[test]
fn word_regex_equals_word_literal() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    word_texts(&ctx);
    for query in [
        "needle",
        "abc",
        "a.b",
        "Result<T>",
        "---",
        "kelvin",
        "café",
        "aa",
        "σ",
        "/a/b",
    ] {
        for sensitive in [false, true] {
            let mut literal = options(query);
            literal.case_mode = case_mode(sensitive);
            literal.whole_word = true;
            let mut pattern = literal.clone();
            pattern.regex = true;
            pattern.query = regex::escape(query);
            let literal = search(&ctx, &literal, &RefreshOptions::QUERY)
                .unwrap()
                .data
                .unwrap();
            let pattern = search(&ctx, &pattern, &RefreshOptions::QUERY)
                .unwrap()
                .data
                .unwrap();
            assert_eq!(literal.count, pattern.count, "{query:?}, {sensitive}");
            assert_eq!(literal.results, pattern.results, "{query:?}, {sensitive}");
        }
    }
}

#[test]
fn word_with_invalid_regex_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let mut opt = options("(");
    opt.regex = true;
    opt.whole_word = true;
    assert!(matches!(
        search(&ctx, &opt, &RefreshOptions::QUERY),
        Err(Error::InvalidArgument(message)) if message == "invalid or unsupported regular expression"
    ));
}

#[test]
fn word_regex_wrapping_is_safe() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    claude(
        &ctx,
        "one",
        None,
        None,
        &[event("user", "foo food xfoo foo bar", None)],
    );
    let mut opt = options("(?x)foo # tail");
    opt.regex = true;
    opt.whole_word = true;
    assert_eq!(session_matches(&ctx, &opt), [("one".into(), 2)].into());
    opt.query = "foo|bar".into();
    assert_eq!(session_matches(&ctx, &opt), [("one".into(), 3)].into());
    opt.query = "foo)|(?:bar".into();
    assert!(matches!(
        search(&ctx, &opt, &RefreshOptions::QUERY),
        Err(Error::InvalidArgument(message)) if message == "invalid or unsupported regular expression"
    ));
}

#[test]
fn word_spot_checks() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    for (id, text) in [
        ("code", "rust code"),
        ("trust", "trust"),
        ("rusty", "rusty"),
        ("underscore", "rust_"),
        ("generic", "use Result<T> here"),
        ("accent", "naïve na"),
    ] {
        claude(&ctx, id, None, None, &[event("user", text, None)]);
    }
    let mut opt = options("rust");
    opt.whole_word = true;
    assert_eq!(session_matches(&ctx, &opt), [("code".into(), 1)].into());
    opt.query = "Result<T>".into();
    assert_eq!(session_matches(&ctx, &opt), [("generic".into(), 1)].into());
    opt.query = "na".into();
    assert_eq!(session_matches(&ctx, &opt), [("accent".into(), 1)].into());
}

#[test]
fn word_regex_counts_only_nonempty_matches() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    claude(&ctx, "one", None, None, &[event("user", " aa xaa a", None)]);
    let mut opt = options("a*");
    opt.regex = true;
    opt.whole_word = true;
    assert_eq!(session_matches(&ctx, &opt), [("one".into(), 2)].into());
}

#[test]
fn inline_case_flags_override_the_case_mode() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    claude(
        &ctx,
        "one",
        None,
        None,
        &[event("user", "NEEDLE Needle needle", None)],
    );
    let mut opt = options("(?-i)Needle");
    opt.regex = true;
    assert_eq!(session_matches(&ctx, &opt), [("one".into(), 1)].into());
    opt.query = "(?i)needle".into();
    opt.case_mode = CaseMode::Sensitive;
    assert_eq!(session_matches(&ctx, &opt), [("one".into(), 3)].into());
}

#[test]
fn native_title_once_kind_independent_and_derived_only_displayed() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    claude(
        &ctx,
        "native",
        Some("needle needle"),
        None,
        &[
            event("user", "needle", None),
            json!({"type":"future","text":"needle"}),
            json!({"type":"assistant","message":{"content":[{"type":"tool_result","content":"needle"}]}}),
        ],
    );
    claude(
        &ctx,
        "derived",
        None,
        None,
        &[event("user", "needle", None)],
    );
    let opt = options("needle");
    let result = search(&ctx, &opt, &RefreshOptions::QUERY)
        .unwrap()
        .data
        .unwrap();
    assert_eq!(result.results[0].session.key.id, "native");
    assert_eq!(result.results[0].score, 16);
    assert_eq!(result.results[0].matches, 5);
    assert_eq!(
        result.results[0].snippets,
        [
            "[title] needle needle",
            "[title] needle needle",
            "[user/message] needle"
        ]
    );
    assert_eq!(result.results[1].score, 3);
    assert_eq!(result.results[1].by_kind.len(), 1);
    let mut opt = opt;
    opt.filter.kinds = BTreeSet::from([Kind::Tool]);
    let result = search(&ctx, &opt, &RefreshOptions::QUERY)
        .unwrap()
        .data
        .unwrap();
    assert_eq!(result.count, 1);
    assert_eq!(result.results[0].score, 11);
    assert_eq!(result.results[0].by_kind["title"], 2);
}

#[test]
fn regex_is_explicit_skips_zero_width_and_rejects_unsupported_syntax() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    claude(
        &ctx,
        "one",
        None,
        None,
        &[event("user", "aaa a.b axb", None)],
    );
    assert_eq!(
        search(&ctx, &options("a.b"), &RefreshOptions::QUERY)
            .unwrap()
            .data
            .unwrap()
            .results[0]
            .matches,
        1
    );
    let mut opt = options("a.b");
    opt.regex = true;
    assert_eq!(
        search(&ctx, &opt, &RefreshOptions::QUERY)
            .unwrap()
            .data
            .unwrap()
            .results[0]
            .matches,
        2
    );
    opt.query = "a*".into();
    let result = search(&ctx, &opt, &RefreshOptions::QUERY)
        .unwrap()
        .data
        .unwrap();
    assert_eq!(result.results[0].matches, 3);
    opt.query = "^|$".into();
    assert_eq!(
        search(&ctx, &opt, &RefreshOptions::QUERY)
            .unwrap()
            .data
            .unwrap()
            .count,
        0
    );
    for query in ["(?=a)", "(a)\\1", "["] {
        opt.query = query.into();
        assert!(search(&ctx, &opt, &RefreshOptions::QUERY).is_err());
    }
    assert!(search(&ctx, &options(""), &RefreshOptions::QUERY).is_err());
}

#[test]
fn snippets_use_scalar_context_whitespace_and_bounded_limits() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    claude(
        &ctx,
        "one",
        None,
        None,
        &[event("user", "🐌αβ\n\tNEEDLE\u{1c}γδε🐌", None)],
    );
    let mut opt = options("needle");
    opt.context_chars = 2;
    assert_eq!(
        search(&ctx, &opt, &RefreshOptions::QUERY)
            .unwrap()
            .data
            .unwrap()
            .results[0]
            .snippets,
        ["[user/message] …NEEDLE γ…"]
    );
    opt.context_chars = 0;
    assert_eq!(
        search(&ctx, &opt, &RefreshOptions::QUERY)
            .unwrap()
            .data
            .unwrap()
            .results[0]
            .snippets,
        ["[user/message] …NEEDLE…"]
    );
    opt.max_snippets = 0;
    assert_eq!(
        search(&ctx, &opt, &RefreshOptions::QUERY)
            .unwrap()
            .data
            .unwrap()
            .results[0]
            .snippets
            .len(),
        0
    );
}

#[test]
fn ordering_and_top_limits_are_deterministic() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    for (id, text, time) in [
        ("z", "needle needle", "2026-01-01T00:00:00Z"),
        ("b", "needle", "2026-02-01T00:00:00Z"),
        ("a", "needle", "2026-02-01T00:00:00Z"),
        ("c", "needle needle", "2026-02-01T00:00:00Z"),
    ] {
        claude(&ctx, id, None, None, &[event("user", text, Some(time))]);
    }
    let mut opt = options("needle");
    opt.max_results = 3;
    let ids = |r: SearchResult| {
        r.results
            .into_iter()
            .map(|h| h.session.key.id)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        ids(search(&ctx, &opt, &RefreshOptions::QUERY)
            .unwrap()
            .data
            .unwrap()),
        ["c", "z", "a"]
    );
    opt.sort = Sort::Recent;
    assert_eq!(
        ids(search(&ctx, &opt, &RefreshOptions::QUERY)
            .unwrap()
            .data
            .unwrap()),
        ["c", "a", "b"]
    );
}

#[test]
fn scope_app_and_source_mtime_follow_reference_rules() {
    let dir = tempfile::tempdir().unwrap();
    let mut ctx = context(dir.path());
    ctx.now_ms = 200 * 86_400_000;
    let paths = [
        ("current", Some("/fixture/project")),
        ("sibling", Some("/fixture/other")),
        ("descendant", Some("/fixture/project/child")),
        ("outside", Some("/outside/project")),
        ("unknown", None),
    ];
    for (id, cwd) in paths {
        let path = claude(
            &ctx,
            id,
            None,
            cwd,
            &[event("user", "needle", Some("1970-01-01T00:00:00Z"))],
        );
        backdate(&path);
    }
    let mut opt = options("needle");
    opt.filter.days = Some(1);
    opt.filter.scope = Scope::Siblings;
    assert_eq!(
        search(&ctx, &opt, &RefreshOptions::QUERY)
            .unwrap()
            .data
            .unwrap()
            .count,
        2
    );
    opt.filter.scope = Scope::Current;
    opt.filter.cwd = "/fixture/else/../project".into();
    assert_eq!(
        search(&ctx, &opt, &RefreshOptions::QUERY)
            .unwrap()
            .data
            .unwrap()
            .count,
        1
    );
    opt.filter.app = Some("OUTSIDE".into());
    assert_eq!(
        search(&ctx, &opt, &RefreshOptions::QUERY)
            .unwrap()
            .data
            .unwrap()
            .results[0]
            .session
            .key
            .id,
        "outside"
    );
    opt.filter.app = None;
    opt.filter.scope = Scope::All;
    assert_eq!(
        search(&ctx, &opt, &RefreshOptions::QUERY)
            .unwrap()
            .data
            .unwrap()
            .count,
        5
    );
    opt.filter.days = Some(0);
    assert_eq!(
        search(&ctx, &opt, &RefreshOptions::QUERY)
            .unwrap()
            .data
            .unwrap()
            .count,
        0
    );
}

#[test]
fn duplicate_archive_copy_does_not_duplicate_search_or_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let path = claude(&ctx, "one", None, None, &[event("user", "needle", None)]);
    let archive = ctx.roots.archive.as_ref().unwrap().join("copy.jsonl");
    write(&archive, &fs::read_to_string(&path).unwrap());
    let result = search(&ctx, &options("needle"), &RefreshOptions::QUERY)
        .unwrap()
        .data
        .unwrap();
    assert_eq!(result.count, 1);
    assert_eq!(result.results[0].matches, 1);
    assert!(!result.results[0].session.archived);
    fs::remove_file(path).unwrap();
    let result = search(&ctx, &options("needle"), &RefreshOptions::QUERY)
        .unwrap()
        .data
        .unwrap();
    assert_eq!(result.count, 1);
    assert!(result.results[0].session.archived);
}

fn with_coverage(ctx: &Context, coverage: Coverage) -> Context {
    let mut varied = ctx.clone().with_coverage(coverage, ctx.coverage_explicit);
    varied.index_dir = ctx.index_dir.with_extension(format!("{coverage:?}"));
    varied
}

fn found(ctx: &Context, query: &str, regex: bool) -> (u64, Vec<String>) {
    let mut opt = options(query);
    opt.regex = regex;
    let result = search(ctx, &opt, &RefreshOptions::QUERY).unwrap();
    assert!(!result.incomplete, "{:?}", result.diagnostics);
    let data = result.data.unwrap();
    data.results
        .first()
        .map_or((0, Vec::new()), |hit| (hit.matches, hit.snippets.clone()))
}

#[test]
fn compact_searches_only_tool_result_tails_on_every_path() {
    let dir = tempfile::tempdir().unwrap();
    let base = context(dir.path());
    let mut head = "early-literal Q# \0nul ".to_string();
    head.push_str(&".".repeat(8000));
    head.push_str("前日");
    let mut tail = "本 tail \0nul ".to_string();
    let end = " late-literal J@";
    tail.push_str(&".".repeat(2047 - tail.len() - end.len()));
    tail.push_str(end);
    assert_eq!(tail.len(), 2047);
    let text = head + &tail;
    assert!(text.len() > 10_000);
    claude(
        &base,
        "long",
        None,
        None,
        &[json!({"type":"user","message":{"content":[{"type":"tool_result","content":text}]}})],
    );
    let compact = with_coverage(&base, Coverage::Compact);
    let full = with_coverage(&base, Coverage::Full);
    for (query, compact_count, full_count) in [
        ("early-literal", 0, 1),
        ("late-literal", 1, 1),
        ("Q#", 0, 1),
        ("J@", 1, 1),
        ("日本", 0, 1),
        ("本 t", 1, 1),
        ("\0nul", 1, 2),
    ] {
        for regex in [false, true] {
            assert_eq!(
                found(&compact, query, regex).0,
                compact_count,
                "compact {query:?} regex={regex}"
            );
            assert_eq!(
                found(&full, query, regex).0,
                full_count,
                "full {query:?} regex={regex}"
            );
        }
    }
    assert_eq!(found(&compact, "early-lit+eral", true).0, 0);
    assert_eq!(found(&full, "early-lit+eral", true).0, 1);
    assert_eq!(found(&compact, "^本", true).0, 1);
    assert_eq!(found(&full, "^本", true).0, 0);
    assert_eq!(found(&full, "^early", true).0, 1);
    let (_, snippets) = found(&compact, "本", false);
    assert_eq!(snippets, ["[user/tool] 本 tail \0n…"]);
    let mut opt = options("late-literal");
    opt.patterns.not_patterns.push("early-literal".into());
    for warm in [false, true] {
        if warm {
            for ctx in [&compact, &full] {
                refresh(ctx, &opt.filter.agents, &RefreshOptions::FULL).unwrap();
            }
        }
        assert_eq!(session_matches(&compact, &opt), [("long".into(), 1)].into());
        assert_eq!(session_matches(&full, &opt), [].into());
    }
    let mut stored = Vec::new();
    entries(
        &compact,
        &"claude:long".parse().unwrap(),
        &RefreshOptions::QUERY,
        &mut |entry| {
            stored.push((entry.text, entry.searchable));
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(stored, [(text, Searchable::ToolResult)]);
}

#[test]
fn duplicate_tool_use_result_is_stored_but_scored_once() {
    let dir = tempfile::tempdir().unwrap();
    let base = context(dir.path());
    claude(
        &base,
        "dup",
        None,
        None,
        &[
            json!({"type":"user","toolUseResult":" dup needle\n","message":{"content":[{"type":"tool_result","content":"dup needle"}]}}),
            json!({"type":"user","toolUseResult":"other needle","message":{"content":[{"type":"tool_result","content":"dup needle"}]}}),
        ],
    );
    for coverage in [Coverage::Compact, Coverage::Full] {
        let ctx = with_coverage(&base, coverage);
        let result = search(&ctx, &options("needle"), &RefreshOptions::QUERY)
            .unwrap()
            .data
            .unwrap();
        assert_eq!(result.results[0].matches, 3, "{coverage:?}");
        assert_eq!(result.results[0].by_kind["tool"], 3);
        let mut stored = Vec::new();
        entries(
            &ctx,
            &"claude:dup".parse().unwrap(),
            &RefreshOptions::QUERY,
            &mut |entry| {
                stored.push((entry.kind, entry.searchable, entry.text));
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            stored,
            [
                (Kind::Tool, Searchable::ToolResult, "dup needle".into()),
                (Kind::Tool, Searchable::Duplicate, " dup needle\n".into()),
                (Kind::Tool, Searchable::ToolResult, "dup needle".into()),
                (Kind::Tool, Searchable::ToolResult, "other needle".into()),
            ]
        );
    }
}

fn entry_filtered_hits(ctx: &Context, opt: &SearchOptions) -> Vec<SearchHit> {
    let run = |options| {
        let result = search(ctx, options, &RefreshOptions::QUERY).unwrap();
        assert!(!result.incomplete, "{:?}", result.diagnostics);
        result.data.unwrap().results
    };
    let literal = run(opt);
    let scan = run(&SearchOptions {
        regex: true,
        ..opt.clone()
    });
    assert_eq!(literal, scan);
    literal
}

fn assert_filtered_messages(hits: &[SearchHit], timestamp: i64, messages: &[&str]) {
    assert_eq!(hits.len(), 1);
    let hit = &hits[0];
    let count = u64::try_from(messages.len()).unwrap();
    assert_eq!(hit.session.key, "claude:mixed".parse().unwrap());
    assert_eq!(hit.matches, count);
    assert_eq!(hit.score, 3 * count);
    assert_eq!(hit.by_kind, [("message".into(), count)].into());
    assert_eq!(hit.snippets, messages);
    assert_eq!(hit.first_match_at, Some(timestamp));
}

fn assert_date_only_filters_skip_titles(
    ctx: &Context,
    opt: &SearchOptions,
    start: i64,
    tool_time: i64,
) {
    for (entry_filter, by_kind) in [
        (
            EntryFilter {
                since: Some(tool_time),
                ..EntryFilter::default()
            },
            [("message".into(), 1), ("tool".into(), 1)].into(),
        ),
        (
            EntryFilter {
                until: Some(start),
                ..EntryFilter::default()
            },
            [("message".into(), 1)].into(),
        ),
    ] {
        let hits = entry_filtered_hits(
            ctx,
            &SearchOptions {
                entry_filter,
                ..opt.clone()
            },
        );
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].session.key, "claude:mixed".parse().unwrap());
        assert_eq!(hits[0].by_kind, by_kind);
    }
}

#[test]
fn entry_filters_match_cold_indexed_and_append_prefix_and_tail() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let start = "2026-11-10T00:00:00Z";
    let end = "2026-11-10T00:00:00.005Z";
    let tool_time = "2026-11-10T00:00:00.003Z";
    let mixed = claude(
        &ctx,
        "mixed",
        Some("needle mixed title"),
        None,
        &[
            event("user", "needle before", Some("2026-11-09T23:59:59.999Z")),
            event("user", "needle start needle", Some(start)),
            json!({"type":"user","isMeta":true,"timestamp":"2026-11-10T00:00:00.001Z","message":{"content":"needle automated needle"}}),
            event(
                "assistant",
                "needle reply",
                Some("2026-11-10T00:00:00.002Z"),
            ),
            json!({"type":"user","timestamp":tool_time,"message":{"content":[{"type":"tool_result","content":"needle tool"}]}}),
            event("user", "needle untimed", None),
            event("user", "needle end", Some(end)),
        ],
    );
    claude(
        &ctx,
        "title-only",
        Some("needle only title"),
        None,
        &[event("user", "different", Some(start))],
    );
    let mut opt = options("needle");
    opt.context_chars = 160;
    opt.max_snippets = 8;
    let messages = ["[user/message] needle start needle"; 2];
    for warm in [false, true] {
        if warm {
            refresh(&ctx, &opt.filter.agents, &RefreshOptions::FULL).unwrap();
        }
        opt.filter.kinds.clear();
        assert_date_only_filters_skip_titles(&ctx, &opt, ts(start), ts(tool_time));
        opt.filter.kinds = BTreeSet::from([Kind::Tool]);
        opt.entry_filter = EntryFilter::default();
        let hits = entry_filtered_hits(&ctx, &opt);
        assert_eq!(
            hits.iter()
                .map(|hit| (hit.session.key.id.as_str(), hit.matches, hit.score))
                .collect::<Vec<_>>(),
            [("mixed", 2, 6), ("title-only", 1, 5)]
        );
        opt.entry_filter.roles = BTreeSet::from(["user".into()]);
        let hits = entry_filtered_hits(&ctx, &opt);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].session.key.id, "mixed");
        assert_eq!((hits[0].matches, hits[0].score), (1, 1));
        assert_eq!(hits[0].by_kind, [("tool".into(), 1)].into());
        assert_eq!(hits[0].snippets, ["[user/tool] needle tool"]);
        assert_eq!(hits[0].first_match_at, Some(ts(tool_time)));
        opt.entry_filter.human_only = true;
        assert_eq!(entry_filtered_hits(&ctx, &opt), []);
        opt.filter.kinds.clear();
        opt.entry_filter.roles.insert("assistant".into());
        opt.entry_filter.since = Some(ts(start));
        opt.entry_filter.until = Some(ts(end));
        assert_filtered_messages(&entry_filtered_hits(&ctx, &opt), ts(start), &messages);
    }

    let lock = fs::File::open(ctx.index_dir.join("writer.lock")).unwrap();
    lock.lock().unwrap();
    let mut transcript = fs::OpenOptions::new().append(true).open(mixed).unwrap();
    writeln!(
        transcript,
        "{}\n{}",
        event("user", "needle appended", Some("2026-11-10T00:00:00.004Z")),
        event("assistant", "needle excluded tail", Some(tool_time)),
    )
    .unwrap();
    let appended = entry_filtered_hits(&ctx, &opt);
    assert_filtered_messages(
        &appended,
        ts(start),
        &[messages[0], messages[1], "[user/message] needle appended"],
    );
    drop(lock);
    refresh(&ctx, &opt.filter.agents, &RefreshOptions::FULL).unwrap();
    assert_eq!(entry_filtered_hits(&ctx, &opt), appended);
}

#[test]
fn invalid_entry_bounds_are_rejected_before_opening_the_index() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let mut opt = options("needle");
    for (since, until, message) in [
        (Some(i64::MIN), None, "since timestamp is out of range"),
        (None, Some(i64::MAX), "until timestamp is out of range"),
        (Some(1), Some(1), "since must precede until"),
        (Some(2), Some(1), "since must precede until"),
    ] {
        opt.entry_filter.since = since;
        opt.entry_filter.until = until;
        assert!(matches!(
            search(&ctx, &opt, &RefreshOptions::FULL),
            Err(Error::InvalidArgument(actual)) if actual == message
        ));
        assert!(!ctx.index_dir.exists());
    }
}

#[test]
fn recent_common_literal_matches_direct_scan_and_candidate_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let cwd = Some("/fixture/project");
    let repeat = event("assistant", "repeated needle", Some("2026-11-02T00:00:00Z"));
    let mut repeated = vec![repeat; 8_200];
    repeated.push(event("user", "large needle", Some("2026-11-02T00:00:00Z")));
    repeated.push(event("assistant", "rollback", Some("2026-11-02T00:00:00Z")));
    claude(&ctx, "large", None, cwd, &repeated);
    claude(
        &ctx,
        "peer",
        None,
        cwd,
        &[event(
            "user",
            "peer needle needle",
            Some("2026-11-02T00:00:00Z"),
        )],
    );
    claude(
        &ctx,
        "newest",
        Some("needle title"),
        cwd,
        &[event(
            "assistant",
            "recent needle rollback",
            Some("2026-11-03T00:00:00Z"),
        )],
    );
    claude(
        &ctx,
        "nul",
        None,
        cwd,
        &[
            event("user", "first\0needle", Some("2026-11-01T00:00:00Z")),
            event("user", "needle\0needle", Some("2026-11-01T00:00:00Z")),
            json!({"type":"assistant","message":{"content":[{"type":"tool_result","content":"ignored needle"}]}}),
        ],
    );
    claude(
        &ctx,
        "outside",
        None,
        Some("/fixture/elsewhere"),
        &[event(
            "user",
            "outside needle",
            Some("2026-11-04T00:00:00Z"),
        )],
    );
    refresh(
        &ctx,
        &BTreeSet::from([Agent::Claude]),
        &RefreshOptions::FULL,
    )
    .unwrap();

    let mut opt = options("needle");
    opt.sort = Sort::Recent;
    opt.filter.scope = Scope::Current;
    opt.filter.kinds = BTreeSet::from([Kind::Message]);
    for (human_only, expected) in [
        (
            false,
            &[("newest", 2), ("large", 8_201), ("peer", 2), ("nul", 3)][..],
        ),
        (true, &[("peer", 2), ("large", 1), ("nul", 3)][..]),
    ] {
        opt.entry_filter.human_only = human_only;
        for max_results in 1..=expected.len() {
            opt.max_results = max_results;
            assert_eq!(
                entry_filtered_hits(&ctx, &opt)
                    .iter()
                    .map(|hit| (hit.session.key.id.as_str(), hit.matches))
                    .collect::<Vec<_>>(),
                expected[..max_results]
            );
        }
    }
    opt.entry_filter.human_only = false;
    opt.max_results = 2;
    opt.patterns.not_patterns = vec!["rollback".into()];
    assert_eq!(
        entry_filtered_hits(&ctx, &opt)
            .iter()
            .map(|hit| (hit.session.key.id.as_str(), hit.matches))
            .collect::<Vec<_>>(),
        [("peer", 2), ("nul", 3)]
    );
}

#[test]
fn live_append_and_replacements_match_refreshed_result() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    let original = event("user", "needle", Some("2026-10-01T00:00:00Z"));
    let append = claude(
        &ctx,
        "append",
        Some("needle title"),
        None,
        &[event("user", "earlier message", None), original.clone()],
    );
    let removed = claude(&ctx, "removed", None, None, std::slice::from_ref(&original));
    claude(
        &ctx,
        "replaced",
        None,
        None,
        std::slice::from_ref(&original),
    );
    let agents = BTreeSet::from([Agent::Claude]);
    let mut existing = fs::read(&append).unwrap();
    assert_eq!(existing.pop(), Some(b'\n'));
    fs::write(&append, existing).unwrap();
    refresh(&ctx, &agents, &RefreshOptions::FULL).unwrap();
    writeln!(
        fs::OpenOptions::new().append(true).open(append).unwrap(),
        "\n{}",
        event("assistant", "another needle", Some("2026-11-01T00:00:00Z"))
    )
    .unwrap();
    fs::remove_file(removed).unwrap();
    claude(
        &ctx,
        "replaced",
        None,
        None,
        &[event("user", "different", None)],
    );
    claude(&ctx, "new", None, None, &[original]);
    let query = |sort| {
        let mut opts = options("needle");
        opts.sort = sort;
        let result = search(&ctx, &opts, &RefreshOptions::QUERY).unwrap();
        assert!(!result.incomplete);
        result.data.unwrap()
    };
    let lock = fs::File::open(ctx.index_dir.join("writer.lock")).unwrap();
    lock.lock().unwrap();
    let live = [query(Sort::Recent), query(Sort::Score)];
    for result in &live {
        assert_eq!(
            result
                .results
                .iter()
                .map(|hit| (hit.session.key.id.as_str(), hit.matches))
                .collect::<Vec<_>>(),
            [("append", 3), ("new", 1)]
        );
    }
    drop(lock);
    refresh(&ctx, &agents, &RefreshOptions::FULL).unwrap();
    assert_eq!(live, [query(Sort::Recent), query(Sort::Score)]);
}

fn backdate(path: &std::path::Path) {
    fs::File::open(path)
        .unwrap()
        .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(17_193_600))
        .unwrap();
}

fn branch_event(text: &str, branch: &str) -> serde_json::Value {
    json!({"type":"user","timestamp":"2026-11-10T10:00:00Z","gitBranch":branch,"message":{"content":text}})
}

fn matching_ids(ctx: &Context, opt: &SearchOptions) -> BTreeSet<String> {
    session_matches(ctx, opt).into_keys().collect()
}

fn filter_fixture(ctx: &Context) {
    claude(
        ctx,
        "main",
        None,
        Some("/work/app"),
        &[branch_event("needle", "main")],
    );
    claude(
        ctx,
        "nested",
        None,
        Some("/work/app/crates/core"),
        &[branch_event("needle", "feature")],
    );
    claude(
        ctx,
        "prefix",
        None,
        Some("/work/application"),
        &[event("user", "needle", None)],
    );
    records(
        &ctx.roots.archive.clone().unwrap().join("project/old.jsonl"),
        &[
            json!({"type":"system","sessionId":"old","cwd":"/work/app"}),
            branch_event("needle", "main"),
        ],
    );
}

#[test]
fn filters_select_archive_status_branch_refs_and_cwd_subtree() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    filter_fixture(&ctx);
    backdate(&ctx.roots.claude_projects.join("project/nested.jsonl"));
    let ids = |values: &[&str]| {
        values
            .iter()
            .map(ToString::to_string)
            .collect::<BTreeSet<_>>()
    };
    let with = |change: &dyn Fn(&mut Filter)| {
        let mut opt = options("needle");
        change(&mut opt.filter);
        opt
    };
    for refresh_first in [false, true] {
        if refresh_first {
            refresh(
                &ctx,
                &BTreeSet::from([Agent::Claude]),
                &RefreshOptions::FULL,
            )
            .unwrap();
        }
        assert_eq!(
            matching_ids(&ctx, &with(&|f| f.archived = Archived::Only)),
            ids(&["old"])
        );
        assert_eq!(
            matching_ids(&ctx, &with(&|f| f.archived = Archived::Exclude)),
            ids(&["main", "nested", "prefix"])
        );
        assert_eq!(
            matching_ids(&ctx, &with(&|f| f.branch = Some("main".into()))),
            ids(&["main", "old"])
        );
        assert_eq!(
            matching_ids(&ctx, &with(&|f| f.branch = Some("Main".into()))),
            ids(&[])
        );
        assert_eq!(
            matching_ids(
                &ctx,
                &with(&|f| {
                    f.scope = Scope::Current;
                    f.cwd = "/elsewhere".into();
                    f.sessions = BTreeSet::from(["claude:nested".parse().unwrap()]);
                })
            ),
            ids(&["nested"])
        );
        assert_eq!(
            matching_ids(
                &ctx,
                &with(&|f| {
                    f.sessions = BTreeSet::from(["claude:main".parse().unwrap()]);
                    f.branch = Some("feature".into());
                })
            ),
            ids(&[])
        );
        assert_eq!(
            matching_ids(
                &ctx,
                &with(&|f| {
                    f.sessions = BTreeSet::from([
                        "claude:main".parse().unwrap(),
                        "claude:nested".parse().unwrap(),
                    ]);
                    f.days = Some(30);
                })
            ),
            ids(&["main"])
        );
        assert_eq!(
            matching_ids(
                &ctx,
                &with(&|f| {
                    f.scope = Scope::Subtree;
                    f.cwd = "/work/app".into();
                })
            ),
            ids(&["main", "nested", "old"])
        );
    }
}

fn iso_day(day: u8) -> String {
    format!("2026-11-{day:02}T10:00:00Z")
}

fn timed(text: &str, day: u8) -> serde_json::Value {
    event("user", text, Some(&iso_day(day)))
}

fn time_fixture(ctx: &Context) {
    let sessions: [(&str, Option<&str>, Vec<serde_json::Value>); 6] = [
        ("early", None, vec![timed("other", 1), timed("needle", 10)]),
        ("late", None, vec![timed("needle", 5), timed("needle", 15)]),
        ("mid", None, vec![timed("needle", 3), timed("other", 8)]),
        ("titled", Some("needle"), vec![timed("other", 2)]),
        ("undated", None, vec![event("user", "needle", None)]),
        ("tail", None, vec![timed("other", 6), timed("other", 7)]),
    ];
    for (id, title, events) in sessions {
        claude(ctx, id, title, None, &events);
    }
}

fn first_matches(ctx: &Context, sort: Sort) -> Vec<(String, Option<i64>)> {
    let mut opt = options("needle");
    opt.sort = sort;
    search(ctx, &opt, &RefreshOptions::QUERY)
        .unwrap()
        .data
        .unwrap()
        .results
        .into_iter()
        .map(|hit| (hit.session.key.id, hit.first_match_at))
        .collect()
}

fn refresh_claude(ctx: &Context) {
    refresh(ctx, &BTreeSet::from([Agent::Claude]), &RefreshOptions::FULL).unwrap();
}

#[test]
fn time_sorts_order_by_activity_and_first_timed_match() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    time_fixture(&ctx);
    let ids = |sort: Sort| {
        first_matches(&ctx, sort)
            .into_iter()
            .map(|(id, _)| id)
            .collect::<Vec<_>>()
    };
    for refresh_first in [false, true] {
        if refresh_first {
            refresh_claude(&ctx);
        }
        assert_eq!(
            ids(Sort::Recent),
            ["late", "early", "mid", "titled", "undated"]
        );
        assert_eq!(
            ids(Sort::LeastRecent),
            ["titled", "mid", "early", "late", "undated"]
        );
        assert_eq!(
            ids(Sort::Oldest),
            ["early", "titled", "mid", "late", "undated"]
        );
        assert_eq!(
            first_matches(&ctx, Sort::FirstMatch),
            [
                ("mid".into(), Some(ts(&iso_day(3)))),
                ("late".into(), Some(ts(&iso_day(5)))),
                ("early".into(), Some(ts(&iso_day(10)))),
                ("titled".into(), None),
                ("undated".into(), None),
            ]
        );
    }
}

#[test]
fn first_match_merges_appended_entries_with_indexed_matches() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    time_fixture(&ctx);
    refresh_claude(&ctx);
    let append = |id: &str, day: u8| {
        let path = ctx
            .roots
            .claude_projects
            .join(format!("project/{id}.jsonl"));
        let mut text = fs::read_to_string(&path).unwrap();
        text.push_str(&(timed("needle", day).to_string() + "\n"));
        fs::write(path, text).unwrap();
    };
    append("tail", 4);
    append("mid", 20);
    assert_eq!(
        first_matches(&ctx, Sort::FirstMatch)[..2],
        [
            ("mid".into(), Some(ts(&iso_day(3)))),
            ("tail".into(), Some(ts(&iso_day(4)))),
        ]
    );
}

#[test]
fn sessions_list_takes_the_subtree_scope() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    filter_fixture(&ctx);
    let mut filter = filter(Agent::Claude);
    filter.scope = Scope::Subtree;
    filter.cwd = "/work/app/crates".into();
    let listed: Vec<_> = sessions(&ctx, &filter, &RefreshOptions::FULL)
        .unwrap()
        .data
        .unwrap()
        .into_iter()
        .map(|session| session.key.id)
        .collect();
    assert_eq!(listed, ["nested"]);
}

#[test]
fn first_match_counts_only_selected_kinds() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    claude(
        &ctx,
        "mixed",
        None,
        None,
        &[
            timed("needle", 3),
            json!({"type":"user","timestamp":iso_day(7),"message":{"content":[{"type":"tool_result","content":"needle"}]}}),
        ],
    );
    let mut opt = options("needle");
    opt.sort = Sort::FirstMatch;
    opt.filter.kinds = BTreeSet::from([Kind::Tool]);
    for refresh_first in [false, true] {
        if refresh_first {
            refresh_claude(&ctx);
        }
        let times: Vec<_> = search(&ctx, &opt, &RefreshOptions::QUERY)
            .unwrap()
            .data
            .unwrap()
            .results
            .into_iter()
            .map(|hit| hit.first_match_at)
            .collect();
        assert_eq!(times, [Some(ts(&iso_day(7)))], "refreshed: {refresh_first}");
    }
}
