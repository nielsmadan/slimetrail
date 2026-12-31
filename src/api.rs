use crate::{
    Agent, Archived, Context, Diagnostic, Entry, Envelope, Error, Filter, ForgetCheck,
    ForgetOptions, ForgetStats, IndexStats, Observer, ReadOptions, ReadPage, RefreshOptions,
    Result, Scope, SearchHit, SearchHitWithSnippets, SearchOptions, SearchResult,
    SearchResultWithSnippets, Session, SessionKey, TailOptions, TailResult, TimelineOptions,
    TimelineResult,
    index::{
        COVERAGE_REBUILD_PENDING, IndexSession, Live, REFRESH_IN_PROGRESS, Refreshed, Rows,
        estimate::INDEX_REQUIRED,
    },
};
use std::{
    collections::{BTreeMap, BTreeSet},
    ops::{ControlFlow, RangeInclusive},
    path::{Path, PathBuf},
    time::Duration,
};

#[doc(hidden)]
pub use crate::search::SearchSnippet;
#[doc(hidden)]
pub use crate::search::validate_limits as validate_search_limits;

pub fn refresh(
    ctx: &Context,
    agents: &BTreeSet<Agent>,
    options: &RefreshOptions<'_>,
) -> Result<Envelope<IndexStats>> {
    IndexSession::open_to_refresh(ctx, options)?.refresh(&selected(agents), options)
}

pub fn forget(ctx: &Context, options: &ForgetOptions<'_>) -> Result<Envelope<ForgetStats>> {
    Ok(Envelope {
        version: 1,
        incomplete: false,
        diagnostics: Vec::new(),
        data: Some(crate::index::forget(ctx, options)?),
    })
}

pub fn forget_check(ctx: &Context, wait: Duration) -> Result<Envelope<ForgetCheck>> {
    Ok(Envelope {
        version: 1,
        incomplete: false,
        diagnostics: Vec::new(),
        data: Some(crate::index::forget_check(ctx, wait)?),
    })
}

pub fn sessions(
    ctx: &Context,
    filter: &Filter,
    refresh: &RefreshOptions<'_>,
) -> Result<Envelope<Vec<Session>>> {
    let (mut index, refreshed) = prepared(ctx, &filter.agents, refresh)?;
    if refreshed.rows == Rows::Unavailable {
        let empty = with_data(refreshed.status, Some(Vec::new()));
        return Ok(index.noting_exclusions(empty));
    }
    let mut status = refreshed.status;
    let mut sessions = Vec::new();
    let mut add = |session| {
        if accepts(ctx, filter, &session) {
            sessions.push(session);
        }
        Ok(())
    };
    let (live, dirty_agents) = live_sessions(
        &mut index,
        &filter.agents,
        &refreshed.rows,
        &mut status,
        |(): &mut (), _| (),
    )?;
    match live {
        Some(live) => live.into_iter().try_for_each(|(session, _)| add(session))?,
        None => index.visit_sessions(&mut add)?,
    }
    let hint = siblings_hint(ctx, filter, &status.diagnostics, sessions.is_empty());
    let mut envelope = with_data(status, Some(sessions));
    envelope.diagnostics.extend(hint);
    let envelope = index.noting_exclusions(envelope);
    index.finish_search(&dirty_agents, refresh.observer);
    Ok(envelope)
}

fn note_omissions(status: &mut Envelope<IndexStats>, diagnostics: Vec<Diagnostic>) {
    status.incomplete |= !diagnostics.is_empty();
    status.diagnostics.extend(diagnostics);
}

type LiveRows<T> = Option<Vec<(Session, Option<Live<T>>)>>;

/// The sessions as the sources have them, if the refresh left the index as it was, and the agents that
/// differ from it.
fn live_sessions<T: Default>(
    index: &mut IndexSession,
    agents: &BTreeSet<Agent>,
    rows: &Rows,
    status: &mut Envelope<IndexStats>,
    collect: impl Fn(&mut T, Entry),
) -> Result<(LiveRows<T>, BTreeSet<Agent>)> {
    let Rows::Live { over_limit } = rows else {
        return Ok((None, BTreeSet::new()));
    };
    let live = index.live_sessions(&selected(agents), over_limit, collect)?;
    note_omissions(status, live.diagnostics);
    Ok((Some(live.sessions), live.dirty_agents))
}

pub fn entries(
    ctx: &Context,
    key: &SessionKey,
    refresh: &RefreshOptions<'_>,
    emit: &mut dyn FnMut(Entry) -> Result<()>,
) -> Result<Envelope<Session>> {
    entries_in(ctx, key, refresh, None, emit)
}

fn entries_in(
    ctx: &Context,
    key: &SessionKey,
    refresh: &RefreshOptions<'_>,
    bounds: Option<&RangeInclusive<u64>>,
    emit: &mut dyn FnMut(Entry) -> Result<()>,
) -> Result<Envelope<Session>> {
    if refresh.mode == crate::RefreshMode::Query {
        return IndexSession::open_for(ctx, refresh)?.exact_entries(key, bounds, emit);
    }
    let (mut index, refreshed) = prepared(ctx, &BTreeSet::from([key.agent]), refresh)?;
    crate::exclude::check(&ctx.exclusions, key)?;
    match refreshed.rows {
        Rows::Unavailable => {
            return Ok(index.noting_exclusions(with_data(refreshed.status, None)));
        }
        Rows::Live { .. } => return index.exact_entries(key, bounds, emit),
        Rows::Indexed => {}
    }
    let status = refreshed.status;
    let session = lookup(&index, key, status.incomplete)?;
    if session.is_some() {
        index.visit_entries_in(key, bounds, emit)?;
    }
    let found = session.is_some();
    let envelope = with_data(status, session);
    Ok(if found {
        index.noting_unmatched(envelope)
    } else {
        index.noting_exclusions(envelope)
    })
}

pub fn tail(
    ctx: &Context,
    key: &SessionKey,
    options: &TailOptions,
) -> Result<Envelope<TailResult>> {
    tail_with(ctx, key, options, None)
}

/// Like [`tail`]. If the observer has dropped sessions cleared from the index in the background, it
/// answers without waiting for that.
pub fn tail_with(
    ctx: &Context,
    key: &SessionKey,
    options: &TailOptions,
    observer: Option<&dyn Observer>,
) -> Result<Envelope<TailResult>> {
    crate::index::tail(ctx, key, options, observer)
}

/// Query mode reads live changes and ignores the refresh build and writer-wait limits. Full mode refreshes synchronously.
pub fn search(
    ctx: &Context,
    options: &SearchOptions,
    refresh: &RefreshOptions<'_>,
) -> Result<Envelope<SearchResult>> {
    search_each(ctx, options, refresh, &mut |_| {
        Ok(ControlFlow::Continue(()))
    })
}

/// Streams ordered hits with the same refresh options as [`search`].
pub fn search_each(
    ctx: &Context,
    options: &SearchOptions,
    refresh: &RefreshOptions<'_>,
    emit: &mut dyn FnMut(&SearchHit) -> Result<ControlFlow<()>>,
) -> Result<Envelope<SearchResult>> {
    search_result(ctx, options, refresh, false, emit)
}

#[doc(hidden)]
pub fn search_for_display(
    ctx: &Context,
    options: &SearchOptions,
    refresh: &RefreshOptions<'_>,
    highlight: bool,
    emit: &mut dyn FnMut(&SearchHitWithSnippets<SearchSnippet>) -> Result<ControlFlow<()>>,
) -> Result<Envelope<SearchResultWithSnippets<SearchSnippet>>> {
    search_result(ctx, options, refresh, highlight, emit)
}

fn search_result<Snippet: From<SearchSnippet>>(
    ctx: &Context,
    options: &SearchOptions,
    refresh: &RefreshOptions<'_>,
    highlight: bool,
    emit: &mut crate::search::Emit<'_, Snippet>,
) -> Result<Envelope<SearchResultWithSnippets<Snippet>>> {
    let pattern = crate::search::pattern(options)?;
    let mut index = IndexSession::open_for(ctx, refresh)?;
    let crate::search::SearchOutcome {
        result,
        diagnostics,
        dirty_agents,
    } = crate::search::run(ctx, &mut index, options, &pattern, highlight, emit, refresh)?;
    let empty = result
        .total
        .as_ref()
        .map_or(result.results.is_empty(), |total| total.sessions == 0);
    let hint = siblings_hint(ctx, &options.filter, &diagnostics, empty);
    let mut envelope = Envelope {
        version: 1,
        incomplete: !diagnostics.is_empty(),
        diagnostics,
        data: Some(result),
    };
    if refresh.mode == crate::RefreshMode::Query && index.coverage_rebuilding()? {
        envelope.diagnostics.push(Diagnostic {
            agent: None,
            source: None,
            code: COVERAGE_REBUILD_PENDING.into(),
            message: "Searching session sources while index coverage is being rebuilt. Run slimetrail index to resume an interrupted rebuild.".into(),
        });
    }
    envelope.diagnostics.extend(crate::search::coverage_notes(
        index.coverage()?,
        ctx.coverage,
        ctx.coverage_explicit,
        &options.filter.kinds,
    ));
    envelope.diagnostics.extend(hint);
    let envelope = index.noting_exclusions(envelope);
    index.finish_search(&dirty_agents, refresh.observer);
    Ok(envelope)
}

const MISSING_SESSIONS: [&str; 3] = [
    INDEX_REQUIRED,
    REFRESH_IN_PROGRESS,
    COVERAGE_REBUILD_PENDING,
];

fn siblings_hint(
    ctx: &Context,
    filter: &Filter,
    diagnostics: &[Diagnostic],
    empty: bool,
) -> Option<Diagnostic> {
    let applies = empty
        && filter.scope == Scope::Siblings
        && filter.sessions.is_empty()
        && effective_app(filter).is_none()
        && !diagnostics
            .iter()
            .any(|d| MISSING_SESSIONS.contains(&d.code.as_str()));
    applies.then(|| siblings_note(&scope_target(ctx, filter)))
}

fn siblings_note(target: &Path) -> Diagnostic {
    let included = target.parent().map_or_else(
        || format!("in {}", target.display()),
        |parent| format!("directly under {}", parent.display()),
    );
    Diagnostic {
        agent: None,
        source: None,
        code: "siblings_scope".into(),
        message: format!(
            "Only sessions started {included} were included; pass `--scope all` to include every directory"
        ),
    }
}

pub fn read(
    ctx: &Context,
    key: &SessionKey,
    options: &ReadOptions,
    refresh: &RefreshOptions<'_>,
) -> Result<Envelope<ReadPage>> {
    if options.max_chars == 0 {
        return Err(Error::InvalidArgument("max_chars must be positive".into()));
    }
    crate::read::run(options, |bounds, emit| {
        entries_in(ctx, key, refresh, bounds, emit)
    })
}

pub fn timeline(
    ctx: &Context,
    options: &TimelineOptions,
    refresh: &RefreshOptions<'_>,
) -> Result<Envelope<TimelineResult>> {
    if options.since >= options.until {
        return Err(Error::InvalidArgument("since must precede until".into()));
    }
    if options.idle_ms == 0 {
        return Err(Error::InvalidArgument("idle_ms must be positive".into()));
    }
    let zone = jiff::tz::TimeZone::get(&ctx.time_zone)?;
    jiff::Timestamp::from_millisecond(options.since)?;
    jiff::Timestamp::from_millisecond(options.until)?;
    let (mut index, refreshed) = prepared(ctx, &options.filter.agents, refresh)?;
    if refreshed.rows == Rows::Unavailable {
        let empty = TimelineResult {
            sessions: Vec::new(),
            daily_active_ms: BTreeMap::new(),
        };
        return Ok(index.noting_exclusions(with_data(refreshed.status, Some(empty))));
    }
    let mut status = refreshed.status;
    let (live, dirty_agents) = live_sessions(
        &mut index,
        &options.filter.agents,
        &refreshed.rows,
        &mut status,
        |events: &mut Vec<_>, entry| events.push(entry.into()),
    )?;
    let (result, diagnostics) = crate::timeline::run(ctx, &index, live, options, &zone)?;
    let hint = siblings_hint(
        ctx,
        &options.filter,
        &status.diagnostics,
        result.sessions.is_empty(),
    );
    note_omissions(&mut status, diagnostics);
    status.diagnostics.extend(hint);
    let envelope = index.noting_exclusions(with_data(status, Some(result)));
    index.finish_search(&dirty_agents, refresh.observer);
    Ok(envelope)
}

fn prepared(
    ctx: &Context,
    agents: &BTreeSet<Agent>,
    refresh: &RefreshOptions<'_>,
) -> Result<(IndexSession, Refreshed)> {
    let mut index = IndexSession::open_for(ctx, refresh)?;
    let refreshed = index.refresh_gated(&selected(agents), refresh)?;
    if refreshed.rows != Rows::Unavailable {
        index.pin()?;
    }
    Ok((index, refreshed))
}

fn lookup(index: &IndexSession, key: &SessionKey, incomplete: bool) -> Result<Option<Session>> {
    let session = index.session(key)?;
    if session.is_none() && !incomplete {
        return Err(crate::index::not_found(index.left_out()));
    }
    Ok(session)
}

fn with_data<T>(status: Envelope<IndexStats>, data: Option<T>) -> Envelope<T> {
    Envelope {
        version: 1,
        incomplete: status.incomplete,
        diagnostics: status.diagnostics,
        data,
    }
}

pub(crate) fn selected(agents: &BTreeSet<Agent>) -> BTreeSet<Agent> {
    if agents.is_empty() {
        BTreeSet::from(Agent::ALL)
    } else {
        agents.clone()
    }
}

pub(crate) fn accepts(ctx: &Context, filter: &Filter, session: &Session) -> bool {
    if !filter.agents.is_empty() && !filter.agents.contains(&session.key.agent) {
        return false;
    }
    if let Some(days) = filter.days {
        let cutoff = ctx.now_ms.saturating_sub(i64::from(days) * 86_400_000);
        if session.source_updated_at.is_none_or(|time| time < cutoff) {
            return false;
        }
    }
    let archived = match filter.archived {
        Archived::Include => true,
        Archived::Only => session.archived,
        Archived::Exclude => !session.archived,
    };
    if !archived {
        return false;
    }
    if let Some(branch) = &filter.branch
        && session.branch.as_ref() != Some(branch)
    {
        return false;
    }
    if !filter.sessions.is_empty() {
        return filter.sessions.contains(&session.key);
    }
    let app = effective_app(filter);
    let Some(cwd) = session.cwd.as_ref().filter(|s| !s.as_os_str().is_empty()) else {
        return filter.scope == Scope::All && app.is_none();
    };
    let actual = crate::paths::normalized(cwd, &ctx.cwd);
    if let Some(app) = app {
        return actual
            .to_string_lossy()
            .to_lowercase()
            .contains(&app.to_lowercase());
    }
    let target = scope_target(ctx, filter);
    match filter.scope {
        Scope::All => true,
        Scope::Current => actual == target,
        Scope::Subtree => actual.starts_with(&target),
        Scope::Siblings => actual == target || actual.parent() == target.parent(),
    }
}

fn effective_app(filter: &Filter) -> Option<&str> {
    filter.app.as_deref().filter(|s| !s.is_empty())
}

fn scope_target(ctx: &Context, filter: &Filter) -> PathBuf {
    crate::paths::normalized(&filter.cwd, &ctx.cwd)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn siblings_hint_is_left_out_while_sessions_are_known_to_be_missing() {
        let ctx = crate::testing::context(Path::new("/work/app"));
        let filter = Filter {
            cwd: "/work/app".into(),
            ..Filter::default()
        };
        let with = |code: &str| {
            let diagnostic = Diagnostic {
                agent: None,
                source: None,
                code: code.into(),
                message: String::new(),
            };
            siblings_hint(&ctx, &filter, &[diagnostic], true).map(|hint| hint.code)
        };
        assert_eq!(with("source_unavailable"), Some("siblings_scope".into()));
        for code in [
            "index_required",
            "refresh_in_progress",
            "coverage_rebuild_pending",
        ] {
            assert_eq!(with(code), None, "{code}");
        }
    }
}
