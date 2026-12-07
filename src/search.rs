use crate::{
    CaseMode, Context, Coverage, Diagnostic, EntryFilter, Error, Kind, QuerySet, Result,
    SearchHitWithSnippets, SearchMode, SearchOptions, SearchResultWithSnippets, SearchTotal,
    Session, SessionKey, Sort,
    api::{accepts, selected},
    index::{
        CandidateTerms, IndexSession, Live, Prefilter,
        coverage::{TOOL_RESULT_TAIL, mismatch},
    },
    read::python_whitespace,
};
use jiff::Timestamp;
use regex::{Regex, RegexBuilder, RegexSet};
use regex_automata::meta::Regex as MultiRegex;
use regex_syntax::ast::{self, Ast, ClassSetItem, parse::Parser};
use std::{
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet},
    convert::Infallible,
    ops::{ControlFlow, Range},
};

enum Matcher {
    Single(Regex),
    Multiple(MultiRegex),
}

impl Matcher {
    fn is_match(&self, text: &str) -> bool {
        match self {
            Self::Single(regex) => regex.is_match(text),
            Self::Multiple(regex) => regex.is_match(text),
        }
    }

    fn visit(&self, text: &str, mut emit: impl FnMut(Range<usize>)) {
        match self {
            Self::Single(regex) => regex
                .find_iter(text)
                .filter(|m| !m.is_empty())
                .for_each(|m| emit(m.range())),
            Self::Multiple(regex) => regex.find_iter(text).for_each(|m| emit(m.range())),
        }
    }
}

pub(crate) struct Pattern<'a> {
    terms: Vec<&'a str>,
    negative_terms: Vec<&'a str>,
    matcher: Matcher,
    prefilter: Option<Matcher>,
    presence: Option<RegexSet>,
    exclusion: Option<MultiRegex>,
}

impl Pattern<'_> {
    fn visit(&self, text: &str, emit: impl FnMut(Range<usize>)) {
        if self
            .prefilter
            .as_ref()
            .is_none_or(|prefilter| prefilter.is_match(text))
        {
            self.matcher.visit(text, emit);
        }
    }

    fn result<Snippet>(
        &self,
        options: &SearchOptions,
        results: Vec<SearchHitWithSnippets<Snippet>>,
        total: Option<SearchTotal>,
    ) -> SearchResultWithSnippets<Snippet> {
        let owned = |terms: &[&str]| terms.iter().map(|term| (*term).to_owned()).collect();
        SearchResultWithSnippets {
            query: options.query.clone(),
            agents: selected(&options.filter.agents).into_iter().collect(),
            sort: options.sort,
            count: results.len(),
            results,
            patterns: (self.terms.len() > 1).then(|| owned(&self.terms)),
            not: (!self.negative_terms.is_empty()).then(|| owned(&self.negative_terms)),
            all_match: options.patterns.all_match,
            total,
        }
    }
}

fn unique<'a>(terms: impl Iterator<Item = &'a str>) -> Vec<&'a str> {
    let mut seen = BTreeSet::new();
    terms.filter(|term| seen.insert(*term)).collect()
}

pub(crate) fn pattern(options: &SearchOptions) -> Result<Pattern<'_>> {
    let terms = unique(
        std::iter::once(options.query.as_str())
            .chain(options.patterns.more_patterns.iter().map(String::as_str)),
    );
    let negative_terms = unique(options.patterns.not_patterns.iter().map(String::as_str));
    let count = terms.len() + negative_terms.len();
    if count == 1 && !options.regex && options.query.is_empty() {
        return Err(Error::InvalidArgument(if options.patterns.explicit_input {
            "literal pattern 1 must not be empty".into()
        } else {
            "literal query must not be empty".into()
        }));
    }
    QuerySet::validate_count(count)?;
    validate_limits(
        (options.mode == SearchMode::Ranked).then_some(options.max_results),
        &options.entry_filter,
    )?;
    let (matcher, prefilter, presence) = if count == 1 {
        let (matcher, prefilter) = single_matcher(options)?;
        (matcher, prefilter, None)
    } else {
        multi_matcher(&terms, options)?
    };
    let exclusion = (!negative_terms.is_empty())
        .then(|| build_exclusion(&negative_terms, options, terms.len()))
        .transpose()?;
    Ok(Pattern {
        terms,
        negative_terms,
        matcher,
        prefilter,
        presence,
        exclusion,
    })
}

#[doc(hidden)]
pub fn validate_limits(max_results: Option<usize>, filter: &EntryFilter) -> Result<()> {
    if max_results == Some(0) {
        return Err(Error::InvalidArgument(
            "max_results must be positive".into(),
        ));
    }
    for (name, value) in [("since", filter.since), ("until", filter.until)] {
        if value.is_some_and(|ts| Timestamp::from_millisecond(ts).is_err()) {
            return Err(Error::InvalidArgument(format!(
                "{name} timestamp is out of range"
            )));
        }
    }
    if let (Some(since), Some(until)) = (filter.since, filter.until)
        && since >= until
    {
        return Err(Error::InvalidArgument("since must precede until".into()));
    }
    Ok(())
}

fn invalid_pattern(position: Option<usize>) -> Error {
    let position = position.map_or_else(String::new, |position| format!(" (pattern {position})"));
    Error::InvalidArgument(format!(
        "invalid or unsupported regular expression{position}"
    ))
}

fn patterns_too_large() -> Error {
    Error::InvalidArgument("patterns are too large to compile".into())
}

fn single_matcher(options: &SearchOptions) -> Result<(Matcher, Option<Matcher>)> {
    let position = options.patterns.explicit_input.then_some(1);
    let parsed = options
        .regex
        .then(|| {
            Parser::new()
                .parse_with_comments(&options.query)
                .map_err(|_| invalid_pattern(position))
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
            .map_err(|error| {
                if position.is_some() && matches!(error, regex::Error::CompiledTooBig(_)) {
                    patterns_too_large()
                } else {
                    invalid_pattern(position)
                }
            })
    };
    let body = if options.regex {
        options.query.clone()
    } else {
        regex::escape(&options.query)
    };
    let plain = Matcher::Single(build(&body)?);
    if !options.whole_word {
        return Ok((plain, None));
    }
    // A trailing (?x) comment would otherwise swallow the wrapper's closing parenthesis.
    let tail = comment_guard(parsed.as_ref(), body.len());
    Ok((
        Matcher::Single(build(&whole_word(&format!("{body}{tail}")))?),
        Some(plain),
    ))
}

fn comment_guard(parsed: Option<&ast::WithComments>, body_len: usize) -> &'static str {
    if parsed.is_some_and(|parsed| {
        parsed
            .comments
            .iter()
            .any(|comment| comment.span.end.offset == body_len)
    }) {
        "\n"
    } else {
        ""
    }
}

fn whole_word(body: &str) -> String {
    format!(r"\b{{start-half}}(?:{body})\b{{end-half}}")
}

fn expressions(terms: &[&str], options: &SearchOptions, offset: usize) -> Result<Vec<String>> {
    terms
        .iter()
        .enumerate()
        .map(|(index, query)| expression(options, query, offset + index + 1))
        .collect()
}

fn multi_matcher(
    terms: &[&str],
    options: &SearchOptions,
) -> Result<(Matcher, Option<Matcher>, Option<RegexSet>)> {
    let mut expressions = expressions(terms, options, 0)?;
    let plain = Matcher::Multiple(build_many(&expressions, 0)?);
    let (matcher, prefilter) = if options.whole_word {
        expressions = expressions.iter().map(|body| whole_word(body)).collect();
        (Matcher::Multiple(build_many(&expressions, 0)?), Some(plain))
    } else {
        (plain, None)
    };
    let presence = (options.patterns.all_match && terms.len() > 1)
        .then(|| {
            RegexSet::new(&expressions).map_err(|error| {
                if matches!(error, regex::Error::CompiledTooBig(_)) {
                    patterns_too_large()
                } else {
                    invalid_pattern(None)
                }
            })
        })
        .transpose()?;
    Ok((matcher, prefilter, presence))
}

fn build_exclusion(terms: &[&str], options: &SearchOptions, offset: usize) -> Result<MultiRegex> {
    let mut expressions = expressions(terms, options, offset)?;
    if options.whole_word {
        expressions = expressions.iter().map(|body| whole_word(body)).collect();
    }
    build_many(&expressions, offset)
}

fn expression(options: &SearchOptions, query: &str, position: usize) -> Result<String> {
    let invalid = || invalid_pattern(Some(position));
    let parsed = options
        .regex
        .then(|| {
            Parser::new()
                .parse_with_comments(query)
                .map_err(|_| invalid())
        })
        .transpose()?;
    let mode = if case_sensitive(options.case_mode, query, parsed.as_ref().map(|p| &p.ast)) {
        "-i"
    } else {
        "i"
    };
    let wrapped = if options.regex {
        let tail = comment_guard(parsed.as_ref(), query.len());
        format!("(?{mode}:{query}{tail})")
    } else {
        format!("(?{mode}:{})", regex::escape(query))
    };
    if query.is_empty()
        || (options.regex
            && regex_syntax::parse(&wrapped)
                .map_err(|_| invalid())?
                .properties()
                .minimum_len()
                == Some(0))
    {
        return Err(Error::InvalidArgument(format!(
            "pattern {position} can match empty text; multiple patterns must match non-empty text"
        )));
    }
    Ok(wrapped)
}

fn build_many(expressions: &[String], offset: usize) -> Result<MultiRegex> {
    MultiRegex::builder()
        .configure(MultiRegex::config().nfa_size_limit(Some(10 * (1 << 20))))
        .build_many(expressions)
        .map_err(|error| {
            if error.size_limit().is_some() {
                patterns_too_large()
            } else {
                invalid_pattern(error.pattern().map(|id| offset + id.as_usize() + 1))
            }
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
    entry_index: Option<u64>,
}

impl SearchSnippet {
    pub const fn text(&self) -> &str {
        self.text.as_str()
    }

    fn preview(&self, with_locations: bool) -> std::borrow::Cow<'_, str> {
        self.entry_index.filter(|_| with_locations).map_or_else(
            || self.text().into(),
            |index| format!("[entry {index}] {}", self.text()).into(),
        )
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
    first_match_at: Option<i64>,
    present: BTreeSet<usize>,
    excluded: bool,
}

impl Tally {
    fn count_into(self, total: &mut SearchTotal) {
        total.sessions += 1;
        total.matches += self.matches;
        for (kind, count) in self.by_kind {
            *total.by_kind.entry(kind).or_default() += count;
        }
    }
    fn admitted(&self, pattern: &Pattern<'_>) -> bool {
        self.matches > 0
            && !self.excluded
            && pattern
                .presence
                .as_ref()
                .is_none_or(|set| self.present.len() == set.len())
    }

    fn hit<Snippet: From<SearchSnippet>>(
        self,
        session: Session,
        with_locations: bool,
    ) -> SearchHitWithSnippets<Snippet> {
        let snippet_locations = with_locations.then(|| {
            self.snippets
                .iter()
                .map(|snippet| snippet.entry_index)
                .collect()
        });
        SearchHitWithSnippets {
            session,
            score: self.score,
            matches: self.matches,
            by_kind: self.by_kind,
            snippets: self.snippets.into_iter().map(Snippet::from).collect(),
            snippet_locations,
            first_match_at: self.first_match_at,
        }
    }

    fn append(&mut self, tail: Self, limit: usize) {
        self.score += tail.score;
        self.matches += tail.matches;
        self.first_match_at = earliest(self.first_match_at, tail.first_match_at);
        self.present.extend(tail.present);
        self.excluded |= tail.excluded;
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

type Changes = BTreeMap<SessionKey, Live<Tally>>;

struct CandidateKeys {
    indexed: Vec<SessionKey>,
    live: Vec<SessionKey>,
}

struct DocumentMatcher<'a> {
    options: &'a SearchOptions,
    pattern: &'a Pattern<'a>,
    highlight: bool,
}
impl DocumentMatcher<'_> {
    const fn snippet_limit(&self) -> usize {
        match self.options.mode {
            SearchMode::Count => 0,
            SearchMode::Ranked => self.options.max_snippets,
        }
    }

    fn accumulate(
        &self,
        hit: &mut Tally,
        text: &str,
        kind: &str,
        role: &str,
        timestamp: Option<i64>,
        entry_index: Option<u64>,
    ) {
        if hit.excluded
            || self
                .pattern
                .exclusion
                .as_ref()
                .is_some_and(|not| not.is_match(text))
        {
            hit.excluded = true;
            return;
        }
        let options = self.options;
        let mut matches = 0;
        let snippet_limit = self.snippet_limit();
        self.pattern.visit(text, |range| {
            matches += 1;
            if hit.snippets.len() < snippet_limit {
                let label = if kind == "title" {
                    "title".into()
                } else {
                    format!("{role}/{kind}")
                };
                hit.snippets.push(snippet(
                    &label,
                    text,
                    range,
                    options.context_chars,
                    self.highlight,
                    entry_index,
                ));
            }
        });
        if matches == 0 {
            return;
        }
        hit.matches += matches;
        *hit.by_kind.entry(kind.into()).or_default() += matches;
        if let Some(set) = &self.pattern.presence
            && hit.present.len() < set.len()
        {
            hit.present.extend(set.matches(text).iter());
        }
        if options.mode == SearchMode::Ranked {
            let weight = match kind {
                "title" => 5,
                "message" => 3,
                "meta" => 2,
                _ => 1,
            };
            hit.score += weight * matches;
            hit.first_match_at = earliest(hit.first_match_at, timestamp);
        }
    }
    fn searchable_title<'s>(&self, session: &'s Session) -> Option<&'s str> {
        (!self.options.entry_filter.is_active()
            && session.title_origin == Some(crate::TitleOrigin::Native))
        .then_some(session.title.as_deref())
        .flatten()
    }

    fn title(&self, session: &Session) -> Tally {
        let mut tally = Tally::default();
        if let Some(title) = self.searchable_title(session) {
            self.accumulate(&mut tally, title, "title", "", None, None);
        }
        tally
    }
    fn entry(&self, tail: &mut Tally, entry: &crate::Entry, coverage: Coverage) {
        let kinds = &self.options.filter.kinds;
        if (kinds.is_empty() || kinds.contains(&entry.kind))
            && self.options.entry_filter.accepts(
                &entry.role,
                entry.kind.as_str(),
                entry.automated,
                entry.timestamp,
            )
            && let Some(start) = crate::index::coverage::searchable_start(
                coverage,
                entry.kind,
                entry.subtype.as_deref(),
                entry.searchable,
                &entry.text,
            )
        {
            self.accumulate(
                tail,
                &entry.text[start..],
                entry.kind.as_str(),
                &entry.role,
                entry.timestamp,
                Some(entry.index),
            );
        }
    }
    fn hydrate(
        &self,
        index: &IndexSession,
        prefilter: &Prefilter,
        session: &Session,
        live: Option<Live<Tally>>,
    ) -> Result<Option<Tally>> {
        if live.as_ref().is_some_and(|change| change.tail.excluded) {
            return Ok(None);
        }
        let mut hit = if live.is_some() {
            self.title(session)
        } else {
            Tally::default()
        };
        if hit.excluded {
            return Ok(None);
        }
        if live.as_ref().is_none_or(|v| v.prefix > 0)
            && let Some(docs) = prefilter.documents(&session.key)
        {
            index.session_documents_until(
                &session.key,
                docs,
                &self.options.filter.kinds,
                &self.options.entry_filter,
                &mut |d| {
                    if live
                        .as_ref()
                        .is_none_or(|v| d.entry_index.is_some_and(|i| i < v.prefix))
                    {
                        self.accumulate(
                            &mut hit,
                            &d.text,
                            &d.kind,
                            d.role.as_deref().unwrap_or(""),
                            d.timestamp,
                            d.entry_index,
                        );
                    }
                    Ok(if hit.excluded {
                        ControlFlow::Break(())
                    } else {
                        ControlFlow::Continue(())
                    })
                },
            )?;
        }
        if let Some(live) = live {
            hit.append(live.tail, self.snippet_limit());
        }
        Ok(hit.admitted(self.pattern).then_some(hit))
    }

    fn candidate_keys(&self, sessions: &[Session], changes: &Changes) -> CandidateKeys {
        let live = if self.options.regex || self.pattern.negative_terms.is_empty() {
            Vec::new()
        } else {
            sessions
                .iter()
                .filter(|session| {
                    changes.get(&session.key).is_some_and(|live| {
                        !live.tail.excluded
                            && (live.tail.matches > 0
                                || self
                                    .searchable_title(session)
                                    .is_some_and(|title| self.pattern.matcher.is_match(title)))
                    })
                })
                .map(|session| session.key.clone())
                .collect()
        };
        CandidateKeys {
            indexed: sessions.iter().map(|session| session.key.clone()).collect(),
            live,
        }
    }

    fn with_candidates<T>(
        &self,
        index: &IndexSession,
        keys: &CandidateKeys,
        probe_recent: bool,
        run: impl FnOnce(bool, &mut dyn FnMut() -> Result<Prefilter>) -> Result<T>,
    ) -> Result<T> {
        index.with_prefilter(
            &CandidateTerms {
                positive: if self.options.regex {
                    &[]
                } else {
                    &self.pattern.terms
                },
                negative: &self.pattern.negative_terms,
                live: &keys.live,
            },
            &keys.indexed,
            &self.options.filter.kinds,
            probe_recent,
            run,
        )
    }

    fn ranked<Snippet: From<SearchSnippet>>(
        &self,
        index: &IndexSession,
        mut sessions: Vec<Session>,
        mut changes: Changes,
        finished: Vec<SearchHitWithSnippets<Snippet>>,
        emit: &mut Emit<'_, Snippet>,
    ) -> Result<Vec<SearchHitWithSnippets<Snippet>>> {
        let options = self.options;
        let keys = self.candidate_keys(&sessions, &changes);
        let mut complete_hits: BTreeMap<_, _> = finished
            .into_iter()
            .map(|hit| (hit.session.key.clone(), hit))
            .collect();
        sessions.extend(complete_hits.values().map(|hit| hit.session.clone()));
        self.with_candidates(
            index,
            &keys,
            options.sort == Sort::Recent,
            |common, build| {
                let mut probes = if common {
                    options.max_results.clamp(16, 128)
                } else {
                    0
                };
                let mut candidates = None;
                let hydrate = |session: Session| {
                    if let Some(hit) = complete_hits.remove(&session.key) {
                        return Ok(Some(hit));
                    }
                    let live = changes.remove(&session.key);
                    let prefilter = if probes > 0 && index.small_search_session(&session.key)? {
                        probes -= 1;
                        &Prefilter::All
                    } else {
                        probes = 0;
                        match &candidates {
                            Some(found) => found,
                            None => candidates.insert(build()?),
                        }
                    };
                    Ok(self
                        .hydrate(index, prefilter, &session, live)?
                        .map(|tally| tally.hit(session, options.with_locations)))
                };
                ordered(sessions, options.sort, options.max_results, hydrate, emit)
            },
        )
    }

    fn count(
        &self,
        index: &IndexSession,
        sessions: Vec<Session>,
        mut changes: Changes,
        mut total: SearchTotal,
    ) -> Result<SearchTotal> {
        let keys = self.candidate_keys(&sessions, &changes);
        self.with_candidates(index, &keys, false, |_, build| {
            let candidates = build()?;
            for session in sessions {
                let live = changes.remove(&session.key);
                if let Some(tally) = self.hydrate(index, &candidates, &session, live)? {
                    tally.count_into(&mut total);
                }
            }
            Ok(total)
        })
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
    pattern: &Pattern<'_>,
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
    let mut total = SearchTotal::default();
    let matcher = DocumentMatcher {
        options,
        pattern,
        highlight,
    };
    let inventory = index.search_inventory(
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
            tally.append(live.tail, matcher.snippet_limit());
            if !tally.admitted(pattern) {
                return None;
            }
            if options.mode == SearchMode::Count {
                tally.count_into(&mut total);
                return None;
            }
            if cold && let Some(observer) = preview.take() {
                let snippet = tally
                    .snippets
                    .first()
                    .map(|s| s.preview(options.with_locations));
                observer.cold_search_match(&session.key, snippet.as_deref());
            }
            insert_ranked(
                &mut finished,
                tally.hit::<Snippet>(session, options.with_locations),
                order(options.sort),
                options.max_results,
            );
            None
        },
    )?;
    let sessions: Vec<_> = inventory
        .sessions
        .into_values()
        .filter(|s| accepts(ctx, &options.filter, s))
        .collect();
    let (results, total) = match options.mode {
        SearchMode::Ranked => (
            matcher.ranked(index, sessions, inventory.changes, finished, emit)?,
            None,
        ),
        SearchMode::Count => (
            Vec::new(),
            Some(matcher.count(index, sessions, inventory.changes, total)?),
        ),
    };
    Ok(SearchOutcome {
        result: pattern.result(options, results, total),
        diagnostics: inventory.diagnostics,
        dirty_agents: inventory.dirty_agents,
    })
}

fn ordered<Snippet>(
    sessions: Vec<Session>,
    sort: Sort,
    max_results: usize,
    hydrate: impl FnMut(Session) -> Result<Option<SearchHitWithSnippets<Snippet>>>,
    emit: &mut Emit<'_, Snippet>,
) -> Result<Vec<SearchHitWithSnippets<Snippet>>> {
    match order(sort) {
        Order::Streamed(time, direction) => {
            time_ordered(sessions, time, direction, max_results, hydrate, emit)
        }
        Order::Score | Order::FirstMatch => ranked(sessions, sort, max_results, hydrate, emit),
    }
}

fn ranked<Snippet>(
    sessions: Vec<Session>,
    sort: Sort,
    max_results: usize,
    mut hydrate: impl FnMut(Session) -> Result<Option<SearchHitWithSnippets<Snippet>>>,
    emit: &mut Emit<'_, Snippet>,
) -> Result<Vec<SearchHitWithSnippets<Snippet>>> {
    let mut best = Vec::new();
    for session in sessions {
        if let Some(hit) = hydrate(session)? {
            insert_ranked(&mut best, hit, order(sort), max_results);
        }
    }
    let mut results = Vec::new();
    let _ = deliver(best, &mut results, emit)?;
    Ok(results)
}

fn time_ordered<Snippet>(
    mut sessions: Vec<Session>,
    time: SessionTime,
    direction: Direction,
    max_results: usize,
    mut hydrate: impl FnMut(Session) -> Result<Option<SearchHitWithSnippets<Snippet>>>,
    emit: &mut Emit<'_, Snippet>,
) -> Result<Vec<SearchHitWithSnippets<Snippet>>> {
    sessions.sort_by(|left, right| {
        chronological(
            session_time(left, time),
            session_time(right, time),
            direction,
        )
        .then_with(|| left.key.cmp(&right.key))
    });
    let mut results = Vec::new();
    let mut tied = Vec::new();
    let mut sessions = sessions.into_iter().peekable();
    while results.len() < max_results
        && let Some(session) = sessions.next()
    {
        let group = session_time(&session, time);
        let remaining = max_results - results.len();
        if let Some(hit) = hydrate(session)? {
            insert_ranked(&mut tied, hit, Order::Streamed(time, direction), remaining);
        }
        if sessions
            .peek()
            .is_none_or(|next| session_time(next, time) != group)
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

#[derive(Clone, Copy)]
enum SessionTime {
    Updated,
    Started,
}

#[derive(Clone, Copy)]
enum Direction {
    NewestFirst,
    EarliestFirst,
}

#[derive(Clone, Copy)]
enum Order {
    Score,
    Streamed(SessionTime, Direction),
    FirstMatch,
}

const fn order(sort: Sort) -> Order {
    match sort {
        Sort::Score => Order::Score,
        Sort::Recent => Order::Streamed(SessionTime::Updated, Direction::NewestFirst),
        Sort::LeastRecent => Order::Streamed(SessionTime::Updated, Direction::EarliestFirst),
        Sort::Oldest => Order::Streamed(SessionTime::Started, Direction::EarliestFirst),
        Sort::FirstMatch => Order::FirstMatch,
    }
}

const fn session_time(session: &Session, time: SessionTime) -> Option<i64> {
    match time {
        SessionTime::Updated => session.updated_at,
        SessionTime::Started => session.started_at,
    }
}

fn chronological(left: Option<i64>, right: Option<i64>, direction: Direction) -> Ordering {
    match (left, right, direction) {
        (Some(left), Some(right), Direction::NewestFirst) => right.cmp(&left),
        (Some(left), Some(right), Direction::EarliestFirst) => left.cmp(&right),
        (Some(_), None, _) => Ordering::Less,
        (None, Some(_), _) => Ordering::Greater,
        (None, None, _) => Ordering::Equal,
    }
}

fn earliest(left: Option<i64>, right: Option<i64>) -> Option<i64> {
    left.into_iter().chain(right).min()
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
    order: Order,
    limit: usize,
) {
    let position = ranked
        .binary_search_by(|other| compare(other, &hit, order))
        .unwrap_or_else(|i| i);
    if position < limit {
        ranked.insert(position, hit);
        ranked.truncate(limit);
    }
}

fn compare<Snippet>(
    left: &SearchHitWithSnippets<Snippet>,
    right: &SearchHitWithSnippets<Snippet>,
    order: Order,
) -> Ordering {
    let score = right.score.cmp(&left.score);
    let by_session = |time, direction| {
        chronological(
            session_time(&left.session, time),
            session_time(&right.session, time),
            direction,
        )
    };
    match order {
        Order::Score => {
            score.then_with(|| by_session(SessionTime::Updated, Direction::NewestFirst))
        }
        Order::Streamed(time, direction) => by_session(time, direction).then(score),
        Order::FirstMatch => chronological(
            left.first_match_at,
            right.first_match_at,
            Direction::EarliestFirst,
        )
        .then(score),
    }
    .then_with(|| left.session.key.agent.cmp(&right.session.key.agent))
    .then_with(|| left.session.key.id.cmp(&right.session.key.id))
}

fn snippet(
    label: &str,
    text: &str,
    found: Range<usize>,
    context: usize,
    highlight: bool,
    entry_index: Option<u64>,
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
        entry_index,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whitespace_match_tracks_only_the_visible_separator() {
        let text = "a \t b";
        let visible = snippet("user/message", text, 1..4, 1, true, None);
        assert_eq!(visible.match_parts(), Some(("[user/message] a", " ", "b")));
        let clipped = snippet("user/message", text, 1..4, 0, true, None);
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

    fn session(id: &str, time: Option<i64>) -> Session {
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
            started_at: time,
            updated_at: time,
            parent: None,
            source: String::new(),
            archived: false,
        }
    }

    type Streamed = (Vec<String>, Vec<String>, Vec<String>);

    fn streamed(sort: Sort, max_results: usize, stop_after: usize) -> Streamed {
        let scores = BTreeMap::from([
            ("a", 1),
            ("b", 3),
            ("c", 0),
            ("d", 2),
            ("e", 5),
            ("e2", 1),
            ("f", 4),
        ]);
        let started = BTreeMap::from([("a", 3), ("b", 4), ("c", 1), ("d", 2), ("e", 2)]);
        let sessions = [
            ("f", None),
            ("e2", None),
            ("a", Some(20)),
            ("b", Some(20)),
            ("c", Some(30)),
            ("d", Some(10)),
            ("e", Some(10)),
        ]
        .map(|(id, updated)| Session {
            started_at: started.get(id).copied(),
            ..session(id, updated)
        })
        .to_vec();
        let mut hydrated = Vec::new();
        let mut emitted = Vec::new();
        let results = ordered(
            sessions,
            sort,
            max_results,
            |session| {
                hydrated.push(session.key.id.clone());
                let score = scores[session.key.id.as_str()];
                Ok((score != 0).then_some(crate::SearchHit {
                    session,
                    score,
                    matches: score,
                    by_kind: BTreeMap::new(),
                    snippets: Vec::new(),
                    snippet_locations: None,
                    first_match_at: None,
                }))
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
        let (hydrated, emitted, returned) = streamed(Sort::Recent, 3, usize::MAX);
        assert_eq!(hydrated, ["c", "a", "b", "d", "e"]);
        assert_eq!(emitted, ["b", "a", "e"]);
        assert_eq!(returned, emitted);
        let (hydrated, emitted, _) = streamed(Sort::Recent, 1, usize::MAX);
        assert_eq!(hydrated, ["c", "a", "b"]);
        assert_eq!(emitted, ["b"]);
        let (_, emitted, _) = streamed(Sort::Recent, 10, usize::MAX);
        assert_eq!(emitted, ["b", "a", "e", "d", "f", "e2"]);
    }

    #[test]
    fn earliest_first_sorts_put_undated_sessions_last_and_stop_early() {
        let (hydrated, emitted, returned) = streamed(Sort::LeastRecent, 3, usize::MAX);
        assert_eq!(hydrated, ["d", "e", "a", "b"]);
        assert_eq!(emitted, ["e", "d", "b"]);
        assert_eq!(returned, emitted);
        let (_, emitted, _) = streamed(Sort::LeastRecent, 10, usize::MAX);
        assert_eq!(emitted, ["e", "d", "b", "a", "f", "e2"]);
        let (hydrated, emitted, _) = streamed(Sort::Oldest, 3, usize::MAX);
        assert_eq!(hydrated, ["c", "d", "e", "a"]);
        assert_eq!(emitted, ["e", "d", "a"]);
        let (_, emitted, _) = streamed(Sort::Oldest, 10, usize::MAX);
        assert_eq!(emitted, ["e", "d", "a", "b", "f", "e2"]);
    }

    #[test]
    fn first_match_ranks_by_earliest_timed_match_then_score() {
        let first_match = BTreeMap::from([
            ("a", (Some(30), 1)),
            ("b", (Some(10), 1)),
            ("c", (None, 9)),
            ("d", (Some(10), 4)),
        ]);
        let sessions = ["a", "b", "c", "d"].map(|id| session(id, Some(100)));
        let mut emitted = Vec::new();
        ordered(
            sessions.to_vec(),
            Sort::FirstMatch,
            10,
            |session| {
                let (first_match_at, score) = first_match[session.key.id.as_str()];
                Ok(Some(crate::SearchHit {
                    session,
                    score,
                    matches: score,
                    by_kind: BTreeMap::new(),
                    snippets: Vec::new(),
                    snippet_locations: None,
                    first_match_at,
                }))
            },
            &mut |hit| {
                emitted.push(hit.session.key.id.clone());
                Ok(ControlFlow::Continue(()))
            },
        )
        .unwrap();
        assert_eq!(emitted, ["d", "b", "a", "c"]);
    }

    #[test]
    fn newest_first_stops_when_the_consumer_breaks() {
        let (hydrated, emitted, returned) = streamed(Sort::Recent, 10, 2);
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
