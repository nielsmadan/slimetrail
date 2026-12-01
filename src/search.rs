use crate::{
    CaseMode, Context, Coverage, Diagnostic, Error, Kind, Result, SearchHitWithSnippets,
    SearchOptions, SearchResultWithSnippets, Session, Sort,
    api::{accepts, selected},
    index::{
        IndexSession,
        coverage::{TOOL_RESULT_TAIL, mismatch},
    },
    read::python_whitespace,
};
use regex::{Regex, RegexBuilder};
use regex_syntax::ast::{self, Ast, ClassSetItem, parse::Parser};
use std::{
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet},
    convert::Infallible,
    ops::{ControlFlow, Range},
};

pub(crate) struct Pattern {
    matcher: Regex,
    prefilter: Option<Regex>,
}

impl Pattern {
    fn find_iter<'t>(&self, text: &'t str) -> impl Iterator<Item = regex::Match<'t>> {
        let possible = self
            .prefilter
            .as_ref()
            .is_none_or(|prefilter| prefilter.is_match(text));
        possible
            .then(|| self.matcher.find_iter(text))
            .into_iter()
            .flatten()
    }
}

pub(crate) fn pattern(options: &SearchOptions) -> Result<Pattern> {
    if !options.regex && options.query.is_empty() {
        return Err(Error::InvalidArgument(
            "literal query must not be empty".into(),
        ));
    }
    if options.max_results == 0 {
        return Err(Error::InvalidArgument(
            "max_results must be positive".into(),
        ));
    }
    let invalid = || Error::InvalidArgument("invalid or unsupported regular expression".into());
    let parsed = options
        .regex
        .then(|| {
            Parser::new()
                .parse_with_comments(&options.query)
                .map_err(|_| invalid())
        })
        .transpose()?;
    let case_sensitive = case_sensitive(
        options.case_mode,
        &options.query,
        parsed.as_ref().map(|parsed| &parsed.ast),
    );
    let build = |pattern: &str| {
        RegexBuilder::new(pattern)
            .case_insensitive(!case_sensitive)
            .build()
            .map_err(|_| invalid())
    };
    let body = if options.regex {
        options.query.clone()
    } else {
        regex::escape(&options.query)
    };
    let plain = build(&body)?;
    if !options.whole_word {
        return Ok(Pattern {
            matcher: plain,
            prefilter: None,
        });
    }
    // A trailing (?x) comment would otherwise swallow the wrapper's closing parenthesis.
    let tail = if parsed.is_some_and(|parsed| {
        parsed
            .comments
            .iter()
            .any(|comment| comment.span.end.offset == body.len())
    }) {
        "\n"
    } else {
        ""
    };
    Ok(Pattern {
        matcher: build(&format!(r"\b{{start-half}}(?:{body}{tail})\b{{end-half}}"))?,
        prefilter: Some(plain),
    })
}

struct UppercaseLiteral(bool);

impl UppercaseLiteral {
    const fn literal(&mut self, literal: &ast::Literal) {
        self.0 |= literal.c.is_uppercase();
    }
}

impl ast::Visitor for UppercaseLiteral {
    type Output = bool;
    type Err = Infallible;
    fn finish(self) -> std::result::Result<bool, Infallible> {
        Ok(self.0)
    }
    fn visit_pre(&mut self, ast: &Ast) -> std::result::Result<(), Infallible> {
        if let Ast::Literal(literal) = ast {
            self.literal(literal);
        }
        Ok(())
    }
    fn visit_class_set_item_pre(
        &mut self,
        item: &ClassSetItem,
    ) -> std::result::Result<(), Infallible> {
        match item {
            ClassSetItem::Literal(literal) => self.literal(literal),
            ClassSetItem::Range(range) => {
                self.literal(&range.start);
                self.literal(&range.end);
            }
            _ => {}
        }
        Ok(())
    }
}

fn case_sensitive(mode: CaseMode, query: &str, regex: Option<&Ast>) -> bool {
    match (mode, regex) {
        (CaseMode::Sensitive, _) => true,
        (CaseMode::Insensitive, _) => false,
        (CaseMode::Smart, None) => query.chars().any(char::is_uppercase),
        (CaseMode::Smart, Some(ast)) => {
            let Ok(found) = ast::visit(ast, UppercaseLiteral(false));
            found
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchSnippet {
    text: String,
    range: Option<Range<usize>>,
}

impl SearchSnippet {
    pub const fn text(&self) -> &str {
        self.text.as_str()
    }

    pub fn match_parts(&self) -> Option<(&str, &str, &str)> {
        let range = self.range.as_ref()?;
        Some((
            self.text.get(..range.start)?,
            self.text.get(range.clone())?,
            self.text.get(range.end..)?,
        ))
    }
}

impl From<SearchSnippet> for String {
    fn from(snippet: SearchSnippet) -> Self {
        snippet.text
    }
}

pub(crate) type Emit<'a, Snippet> =
    dyn FnMut(&SearchHitWithSnippets<Snippet>) -> Result<ControlFlow<()>> + 'a;

#[derive(Default)]
struct Tally {
    score: u64,
    matches: u64,
    by_kind: BTreeMap<String, u64>,
    snippets: Vec<SearchSnippet>,
}

impl Tally {
    fn hit<Snippet: From<SearchSnippet>>(self, session: Session) -> SearchHitWithSnippets<Snippet> {
        SearchHitWithSnippets {
            session,
            score: self.score,
            matches: self.matches,
            by_kind: self.by_kind,
            snippets: self.snippets.into_iter().map(Snippet::from).collect(),
        }
    }

    fn append(&mut self, tail: Self, limit: usize) {
        self.score += tail.score;
        self.matches += tail.matches;
        for (kind, count) in tail.by_kind {
            *self.by_kind.entry(kind).or_default() += count;
        }
        self.snippets.extend(
            tail.snippets
                .into_iter()
                .take(limit.saturating_sub(self.snippets.len())),
        );
    }
}

struct DocumentMatcher<'a> {
    options: &'a SearchOptions,
    pattern: &'a Pattern,
    highlight: bool,
}
impl DocumentMatcher<'_> {
    fn title(&self, session: &Session) -> Tally {
        let mut tally = Tally::default();
        if session.title_origin == Some(crate::TitleOrigin::Native)
            && let Some(title) = &session.title
        {
            accumulate(
                &mut tally,
                title,
                "title",
                "",
                self.options,
                self.pattern,
                self.highlight,
            );
        }
        tally
    }
    fn entry(&self, tail: &mut Tally, entry: &crate::Entry, coverage: Coverage) {
        if let Some(start) = crate::index::coverage::searchable_start(
            coverage,
            entry.kind,
            entry.subtype.as_deref(),
            entry.searchable,
            &entry.text,
        ) {
            accumulate(
                tail,
                &entry.text[start..],
                entry.kind.as_str(),
                &entry.role,
                self.options,
                self.pattern,
                self.highlight,
            );
        }
    }
    fn hydrate<S: From<SearchSnippet>>(
        &self,
        index: &IndexSession,
        prefilter: &crate::index::Prefilter,
        session: Session,
        live: Option<crate::index::Live<Tally>>,
    ) -> Result<SearchHitWithSnippets<S>> {
        let mut hit = if live.is_some() {
            self.title(&session)
        } else {
            Tally::default()
        };
        if live.as_ref().is_none_or(|v| v.prefix > 0)
            && let Some(docs) = prefilter.documents(&session.key)
        {
            index.session_documents(&session.key, docs, &self.options.filter.kinds, &mut |d| {
                if live
                    .as_ref()
                    .is_none_or(|v| d.entry_index.is_some_and(|i| i < v.prefix))
                {
                    accumulate(
                        &mut hit,
                        &d.text,
                        &d.kind,
                        d.role.as_deref().unwrap_or(""),
                        self.options,
                        self.pattern,
                        self.highlight,
                    );
                }
                Ok(())
            })?;
        }
        if let Some(live) = live {
            hit.append(live.tail, self.options.max_snippets);
        }
        Ok(hit.hit(session))
    }
}

pub(crate) struct SearchOutcome<Snippet> {
    pub(crate) result: SearchResultWithSnippets<Snippet>,
    pub(crate) diagnostics: Vec<Diagnostic>,
    pub(crate) dirty_agents: BTreeSet<crate::Agent>,
}

pub(crate) fn run<Snippet: From<SearchSnippet>>(
    ctx: &Context,
    index: &mut IndexSession,
    options: &SearchOptions,
    pattern: &Pattern,
    highlight: bool,
    emit: &mut Emit<'_, Snippet>,
    refresh: &crate::RefreshOptions<'_>,
) -> Result<SearchOutcome<Snippet>> {
    let agents = selected(&options.filter.agents);
    let refreshed = (refresh.mode == crate::RefreshMode::Full)
        .then(|| index.refresh_gated(&agents, refresh))
        .transpose()?;
    index.pin()?;
    let coverage = index.coverage()?;
    let mut preview = refresh.observer;
    let mut finished = Vec::new();
    let matcher = DocumentMatcher {
        options,
        pattern,
        highlight,
    };
    let mut inventory = index.search_inventory(
        &agents,
        refreshed,
        |tail, entry| matcher.entry(tail, &entry, coverage),
        |session, live, cold| {
            if !accepts(ctx, &options.filter, &session) {
                return None;
            }
            if live.prefix > 0 {
                return Some((session, live));
            }
            let mut tally = matcher.title(&session);
            tally.append(live.tail, options.max_snippets);
            if cold
                && tally.matches > 0
                && let Some(observer) = preview.take()
            {
                observer.cold_search_match(
                    &session.key,
                    tally.snippets.first().map(SearchSnippet::text),
                );
            }
            insert_ranked(
                &mut finished,
                tally.hit::<Snippet>(session),
                options.sort,
                options.max_results,
            );
            None
        },
    )?;
    let mut sessions: Vec<_> = inventory
        .sessions
        .into_values()
        .filter(|s| accepts(ctx, &options.filter, s))
        .collect();
    let keys: Vec<_> = sessions.iter().map(|s| s.key.clone()).collect();
    let mut complete_hits: BTreeMap<_, _> = finished
        .into_iter()
        .map(|hit| (hit.session.key.clone(), hit))
        .collect();
    sessions.extend(complete_hits.values().map(|hit| hit.session.clone()));
    let results = index.with_prefilter(
        (!options.regex).then_some(options.query.as_str()),
        &keys,
        &options.filter.kinds,
        options.sort == Sort::Recent,
        |common, build_candidates| {
            let mut probes = if common {
                options.max_results.clamp(16, 128)
            } else {
                0
            };
            let mut candidates = None;
            let hydrate = |session: Session| {
                if let Some(hit) = complete_hits.remove(&session.key) {
                    return Ok(hit);
                }
                let live = inventory.changes.remove(&session.key);
                if probes > 0 && index.small_search_session(&session.key)? {
                    probes -= 1;
                    return matcher.hydrate(index, &crate::index::Prefilter::All, session, live);
                }
                probes = 0;
                let candidates = match &candidates {
                    Some(found) => found,
                    None => candidates.insert(build_candidates()?),
                };
                matcher.hydrate(index, candidates, session, live)
            };
            match options.sort {
                Sort::Score => ranked(sessions, options.max_results, hydrate, emit),
                Sort::Recent => newest_first(sessions, options.max_results, hydrate, emit),
            }
        },
    )?;
    Ok(SearchOutcome {
        result: SearchResultWithSnippets {
            query: options.query.clone(),
            agents: selected(&options.filter.agents).into_iter().collect(),
            sort: options.sort,
            count: results.len(),
            results,
        },
        diagnostics: inventory.diagnostics,
        dirty_agents: inventory.dirty_agents,
    })
}

fn ranked<Snippet>(
    sessions: Vec<Session>,
    max_results: usize,
    mut hydrate: impl FnMut(Session) -> Result<SearchHitWithSnippets<Snippet>>,
    emit: &mut Emit<'_, Snippet>,
) -> Result<Vec<SearchHitWithSnippets<Snippet>>> {
    let mut best = Vec::new();
    for session in sessions {
        insert_ranked(&mut best, hydrate(session)?, Sort::Score, max_results);
    }
    let mut results = Vec::new();
    let _ = deliver(best, &mut results, emit)?;
    Ok(results)
}

fn newest_first<Snippet>(
    mut sessions: Vec<Session>,
    max_results: usize,
    mut hydrate: impl FnMut(Session) -> Result<SearchHitWithSnippets<Snippet>>,
    emit: &mut Emit<'_, Snippet>,
) -> Result<Vec<SearchHitWithSnippets<Snippet>>> {
    sessions.sort_by(|left, right| {
        recency(right)
            .cmp(&recency(left))
            .then_with(|| left.key.cmp(&right.key))
    });
    let mut results = Vec::new();
    let mut tied = Vec::new();
    let mut sessions = sessions.into_iter().peekable();
    while results.len() < max_results
        && let Some(session) = sessions.next()
    {
        let updated = recency(&session);
        let remaining = max_results - results.len();
        insert_ranked(&mut tied, hydrate(session)?, Sort::Recent, remaining);
        if sessions.peek().is_none_or(|next| recency(next) != updated)
            && deliver(std::mem::take(&mut tied), &mut results, emit)?.is_break()
        {
            break;
        }
    }
    Ok(results)
}

fn deliver<Snippet>(
    hits: Vec<SearchHitWithSnippets<Snippet>>,
    results: &mut Vec<SearchHitWithSnippets<Snippet>>,
    emit: &mut Emit<'_, Snippet>,
) -> Result<ControlFlow<()>> {
    for hit in hits {
        let flow = emit(&hit)?;
        results.push(hit);
        if flow.is_break() {
            return Ok(flow);
        }
    }
    Ok(ControlFlow::Continue(()))
}

fn recency(session: &Session) -> i64 {
    session.updated_at.unwrap_or(0)
}

pub(crate) fn coverage_notes(
    index: Coverage,
    config: Coverage,
    explicit: bool,
    kinds: &BTreeSet<Kind>,
) -> Vec<Diagnostic> {
    let note = |code: &str, message: String| Diagnostic {
        agent: None,
        source: None,
        code: code.into(),
        message,
    };
    let tail = format!("{} KB", TOOL_RESULT_TAIL / 1024);
    let limited: Vec<String> = [
        (
            Kind::Meta,
            "--kind meta does not search reasoning in compact coverage".to_string(),
        ),
        (
            Kind::Tool,
            format!(
                "--kind tool searches only the last {tail} of each tool result in compact coverage"
            ),
        ),
    ]
    .into_iter()
    .filter(|(kind, _)| kinds.contains(kind))
    .map(|(_, text)| text)
    .collect();
    let coverage = match (index, limited.is_empty()) {
        (Coverage::Full, _) => None,
        (Coverage::Compact, false) => Some(note(
            "coverage_excluded",
            format!(
                "{}; run `slimetrail index --coverage full` to search everything",
                limited.join("; ")
            ),
        )),
        (Coverage::Compact, true) => (!explicit).then(|| {
            note(
                "search_coverage",
                format!(
                    "Compact coverage: reasoning is not searched, and only the last {tail} of each tool result is searched; run `slimetrail index --coverage full` to search everything"
                ),
            )
        }),
    };
    coverage
        .into_iter()
        .chain(mismatch(index, config).map(|text| note("coverage_mismatch", text.into())))
        .collect()
}

fn insert_ranked<Snippet>(
    ranked: &mut Vec<SearchHitWithSnippets<Snippet>>,
    hit: SearchHitWithSnippets<Snippet>,
    sort: Sort,
    limit: usize,
) {
    if hit.matches == 0 {
        return;
    }
    let position = ranked
        .binary_search_by(|other| compare(other, &hit, sort))
        .unwrap_or_else(|i| i);
    if position < limit {
        ranked.insert(position, hit);
        ranked.truncate(limit);
    }
}

fn compare<Snippet>(
    left: &SearchHitWithSnippets<Snippet>,
    right: &SearchHitWithSnippets<Snippet>,
    sort: Sort,
) -> Ordering {
    let score = right.score.cmp(&left.score);
    let recent = recency(&right.session).cmp(&recency(&left.session));
    match sort {
        Sort::Score => score.then(recent),
        Sort::Recent => recent.then(score),
    }
    .then_with(|| left.session.key.agent.cmp(&right.session.key.agent))
    .then_with(|| left.session.key.id.cmp(&right.session.key.id))
}

fn accumulate(
    hit: &mut Tally,
    text: &str,
    kind: &str,
    role: &str,
    options: &SearchOptions,
    pattern: &Pattern,
    highlight: bool,
) {
    if kind != "title"
        && !options.filter.kinds.is_empty()
        && !options
            .filter
            .kinds
            .iter()
            .any(|selected| selected.as_str() == kind)
    {
        return;
    }
    let weight = match kind {
        "title" => 5,
        "message" => 3,
        "meta" => 2,
        _ => 1,
    };
    for found in pattern.find_iter(text).filter(|m| !m.is_empty()) {
        hit.matches += 1;
        hit.score += weight;
        *hit.by_kind.entry(kind.into()).or_default() += 1;
        if hit.snippets.len() < options.max_snippets {
            let label = if kind == "title" {
                "title".into()
            } else {
                format!("{role}/{kind}")
            };
            hit.snippets.push(snippet(
                &label,
                text,
                found.range(),
                options.context_chars,
                highlight,
            ));
        }
    }
}

fn snippet(
    label: &str,
    text: &str,
    found: Range<usize>,
    context: usize,
    highlight: bool,
) -> SearchSnippet {
    let left = if context == 0 {
        found.start
    } else {
        text[..found.start]
            .char_indices()
            .rev()
            .nth(context - 1)
            .map_or(0, |(i, _)| i)
    };
    let right = text[found.end..]
        .char_indices()
        .nth(context)
        .map_or(text.len(), |(i, _)| found.end + i);
    let mut snippet = format!("[{label}] ");
    if left > 0 {
        snippet.push('…');
    }
    let body_start = snippet.len();
    let mut range = None;
    let mut space_start = None;
    for (offset, ch) in text[left..right].char_indices() {
        let offset = left + offset;
        if python_whitespace(ch) {
            if snippet.len() > body_start {
                space_start.get_or_insert(offset);
            }
            continue;
        }
        if let Some(space) = space_start.take() {
            let at = snippet.len();
            snippet.push(' ');
            if highlight && space < found.end && found.start < offset {
                range.get_or_insert(at..at).end = snippet.len();
            }
        }
        let at = snippet.len();
        snippet.push(ch);
        if highlight && found.contains(&offset) {
            range.get_or_insert(at..at).end = snippet.len();
        }
    }
    if right < text.len() {
        snippet.push('…');
    }
    SearchSnippet {
        text: snippet,
        range,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whitespace_match_tracks_only_the_visible_separator() {
        let text = "a \t b";
        let visible = snippet("user/message", text, 1..4, 1, true);
        assert_eq!(visible.match_parts(), Some(("[user/message] a", " ", "b")));
        let clipped = snippet("user/message", text, 1..4, 0, true);
        assert_eq!(
            (clipped.text(), clipped.match_parts()),
            ("[user/message] ……", None)
        );
    }

    fn codes(index: Coverage, config: Coverage, explicit: bool, kinds: &[Kind]) -> Vec<String> {
        coverage_notes(index, config, explicit, &kinds.iter().copied().collect())
            .into_iter()
            .map(|d| d.code)
            .collect()
    }

    #[test]
    fn coverage_notes_follow_explicit_config_kinds_and_mismatch() {
        let compact = Coverage::Compact;
        let full = Coverage::Full;
        assert_eq!(codes(compact, compact, false, &[]), ["search_coverage"]);
        assert_eq!(codes(compact, compact, true, &[]), Vec::<String>::new());
        assert_eq!(
            codes(compact, compact, true, &[Kind::Tool]),
            ["coverage_excluded"]
        );
        assert_eq!(
            codes(compact, full, true, &[Kind::Meta]),
            ["coverage_excluded", "coverage_mismatch"]
        );
        assert_eq!(codes(full, compact, false, &[]), ["coverage_mismatch"]);
        assert_eq!(codes(full, full, true, &[Kind::Meta]), Vec::<String>::new());
    }

    #[test]
    fn smart_case_counts_only_literal_uppercase() {
        for (query, regex, expected) in [
            ("foo", false, false),
            ("Foo", false, true),
            ("ÉCOLE", false, true),
            ("école", false, false),
            (r"\w+", true, false),
            (r"\W", true, false),
            (r"\p{Lu}", true, false),
            ("[[:upper:]]", true, false),
            ("[A-Z]", true, true),
            ("[a[B]]", true, true),
            (r"\x41", true, true),
            (r"\x6A", true, false),
            ("(?i)foo", true, false),
            ("(?x)foo # Comment", true, false),
            ("foo|Bar", true, true),
        ] {
            let ast = regex.then(|| Parser::new().parse(query).unwrap());
            assert_eq!(
                case_sensitive(CaseMode::Smart, query, ast.as_ref()),
                expected,
                "{query} regex={regex}"
            );
        }
    }

    fn session(id: &str, updated_at: Option<i64>) -> Session {
        Session {
            key: crate::SessionKey {
                agent: crate::Agent::Codex,
                id: id.into(),
            },
            title: None,
            title_origin: None,
            source_updated_at: None,
            cwd: None,
            branch: None,
            started_at: None,
            updated_at,
            parent: None,
            source: String::new(),
            archived: false,
        }
    }

    fn streamed(max_results: usize, stop_after: usize) -> (Vec<String>, Vec<String>, Vec<String>) {
        let scores = BTreeMap::from([("a", 1), ("b", 3), ("c", 0), ("d", 2), ("e", 5), ("f", 4)]);
        let sessions = vec![
            session("f", None),
            session("a", Some(20)),
            session("b", Some(20)),
            session("c", Some(30)),
            session("d", Some(10)),
            session("e", Some(10)),
        ];
        let mut hydrated = Vec::new();
        let mut emitted = Vec::new();
        let results = newest_first(
            sessions,
            max_results,
            |session| {
                hydrated.push(session.key.id.clone());
                let score = scores[session.key.id.as_str()];
                Ok(crate::SearchHit {
                    session,
                    score,
                    matches: score,
                    by_kind: BTreeMap::new(),
                    snippets: Vec::new(),
                })
            },
            &mut |hit| {
                emitted.push(hit.session.key.id.clone());
                Ok(if emitted.len() == stop_after {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                })
            },
        )
        .unwrap();
        let returned = results.into_iter().map(|hit| hit.session.key.id).collect();
        (hydrated, emitted, returned)
    }

    #[test]
    fn newest_first_orders_ties_by_score_and_stops_after_the_last_needed_group() {
        let (hydrated, emitted, returned) = streamed(3, usize::MAX);
        assert_eq!(hydrated, ["c", "a", "b", "d", "e"]);
        assert_eq!(emitted, ["b", "a", "e"]);
        assert_eq!(returned, emitted);
        let (hydrated, emitted, _) = streamed(1, usize::MAX);
        assert_eq!(hydrated, ["c", "a", "b"]);
        assert_eq!(emitted, ["b"]);
        let (_, emitted, _) = streamed(10, usize::MAX);
        assert_eq!(emitted, ["b", "a", "e", "d", "f"]);
    }

    #[test]
    fn newest_first_stops_when_the_consumer_breaks() {
        let (hydrated, emitted, returned) = streamed(10, 2);
        assert_eq!(hydrated, ["c", "a", "b"]);
        assert_eq!(emitted, ["b", "a"]);
        assert_eq!(returned, emitted);
    }

    #[test]
    fn explicit_case_modes_ignore_the_query() {
        assert!(case_sensitive(CaseMode::Sensitive, "foo", None));
        assert!(!case_sensitive(CaseMode::Insensitive, "Foo", None));
    }
}
