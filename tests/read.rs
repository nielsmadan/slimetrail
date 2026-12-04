#[allow(dead_code)]
mod query_support;
#[allow(dead_code)]
mod support;
use query_support::*;
use slimetrail::*;

#[test]
fn scalar_pages_concatenate_across_timestamps_headers_and_multibyte_text() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    claude(
        &ctx,
        "one",
        None,
        None,
        &[
            event("user", "before window", None),
            event(
                "user",
                "α🐌e\u{301}\nline \t\u{1f}",
                Some("2026-01-02T03:04:05+03:00"),
            ),
            event("assistant", "完了", None),
            event("user", "✦", None),
            event("assistant", "after window", None),
        ],
    );
    let key = "claude:one".parse().unwrap();
    for (window, expected) in [
        (
            None,
            "[user/message]\nbefore window\n\n2026-01-02T03:04:05+03:00 [user/message]\nα🐌e\u{301}\nline\n\n[assistant/message]\n完了\n\n[user/message]\n✦\n\n[assistant/message]\nafter window\n\n",
        ),
        (
            Some(EntryWindow {
                index: 2,
                context: 1,
            }),
            "[entry 1] 2026-01-02T03:04:05+03:00 [user/message]\nα🐌e\u{301}\nline\n\n[entry 2] [assistant/message]\n完了\n\n[entry 3] [user/message]\n✦\n\n",
        ),
    ] {
        let full = read(
            &ctx,
            &key,
            &ReadOptions {
                mode: ReadMode::Log,
                offset: 0,
                max_chars: 1000,
                window,
            },
            &RefreshOptions::QUERY,
        )
        .unwrap()
        .data
        .unwrap();
        assert_eq!(full.text, expected);
        assert_eq!(full.total_chars, expected.chars().count());
        for size in [1, 2, 7, 37, 100] {
            let mut combined = String::new();
            let mut offset = 0;
            loop {
                let page = read(
                    &ctx,
                    &key,
                    &ReadOptions {
                        mode: ReadMode::Log,
                        offset,
                        max_chars: size,
                        window,
                    },
                    &RefreshOptions::QUERY,
                )
                .unwrap()
                .data
                .unwrap();
                assert_eq!(page.returned_chars, page.text.chars().count());
                assert_eq!(page.total_chars, full.total_chars);
                combined.push_str(&page.text);
                match page.next_offset {
                    Some(next) => {
                        assert_eq!(next, offset + page.returned_chars);
                        offset = next;
                    }
                    None => break,
                }
            }
            assert_eq!(combined, expected);
        }
    }
}

#[test]
fn entry_windows_clip_to_transcript_edges_without_replacing_hidden_neighbors() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    claude(
        &ctx,
        "one",
        None,
        None,
        &[
            event("user", "first", None),
            serde_json::json!({"type":"assistant", "message":{"content":[
                {"type":"thinking", "thinking":"hidden neighbor"},
                {"type":"text", "text":"center"},
                {"type":"tool_use", "name":"Shell", "input":"hidden tool"},
            ]}}),
            event("user", "last", None),
        ],
    );
    let key = "claude:one".parse().unwrap();
    let window = |mode, index, context| {
        read(
            &ctx,
            &key,
            &ReadOptions {
                mode,
                offset: 0,
                max_chars: 1000,
                window: Some(EntryWindow { index, context }),
            },
            &RefreshOptions::QUERY,
        )
        .unwrap()
        .data
        .unwrap()
        .text
    };
    let headings = |body: String| {
        body.lines()
            .filter(|line| line.starts_with("[entry "))
            .collect::<Vec<_>>()
            .join("\n")
    };
    assert_eq!(
        headings(window(ReadMode::Log, 0, 1)),
        "[entry 0] [user/message]\n[entry 1] [assistant/meta]"
    );
    assert_eq!(
        headings(window(ReadMode::Log, 4, 1)),
        "[entry 3] [assistant/tool]\n[entry 4] [user/message]"
    );
    assert_eq!(
        window(ReadMode::Log, 4, u64::MAX),
        window(ReadMode::Log, 2, 2)
    );
    let center = "[entry 2] [assistant/message]\ncenter\n\n";
    assert_eq!(window(ReadMode::Log, 2, 0), center);
    assert_eq!(window(ReadMode::Lite, 2, 1), center);
}

#[test]
fn full_read_refreshes_and_publishes_the_index() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    claude(&ctx, "one", None, None, &[event("user", "text", None)]);
    let key = "claude:one".parse().unwrap();
    let result = read(
        &ctx,
        &key,
        &ReadOptions {
            mode: ReadMode::Lite,
            offset: 0,
            max_chars: 100,
            window: None,
        },
        &RefreshOptions::FULL,
    )
    .unwrap();
    assert!(!result.incomplete, "{:?}", result.diagnostics);
    assert_eq!(result.data.unwrap().text, "[user/message]\ntext\n\n");
    let stats = refresh(
        &ctx,
        &std::collections::BTreeSet::from([Agent::Claude]),
        &RefreshOptions::QUERY,
    )
    .unwrap()
    .data
    .unwrap();
    assert_eq!((stats.reused, stats.reparsed), (1, 0));
}

#[test]
fn beyond_end_is_empty_and_zero_limit_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = context(dir.path());
    claude(&ctx, "one", None, None, &[event("user", "text", None)]);
    let key = "claude:one".parse().unwrap();
    let page = read(
        &ctx,
        &key,
        &ReadOptions {
            mode: ReadMode::Lite,
            offset: usize::MAX,
            max_chars: 3,
            window: None,
        },
        &RefreshOptions::QUERY,
    )
    .unwrap()
    .data
    .unwrap();
    assert_eq!(page.text, "");
    assert_eq!(page.returned_chars, 0);
    assert!(!page.truncated);
    assert_eq!(page.next_offset, None);
    assert!(
        read(
            &ctx,
            &key,
            &ReadOptions {
                mode: ReadMode::Lite,
                offset: 0,
                max_chars: 0,
                window: None,
            },
            &RefreshOptions::QUERY
        )
        .is_err()
    );
}
