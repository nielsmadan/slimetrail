use super::{
    IndexSession, Refreshed, Rows, Writer,
    estimate::{self, Gate, Work},
    hooks, links, schema, scrub,
    store::{self, SourceStatus},
};
use crate::{
    Agent, AgentEstimate, AppendState, BuildPolicy, CachedSource, Coverage, Diagnostic, Discovery,
    DiscoveryCache, Envelope, Error, IndexStats, JobEstimate, Observer, ParsedSession, Progress,
    RawSession, Rebuild, RefreshEvent, RefreshMode, RefreshOptions, Result, SessionKey,
    SourceState,
    exclude::MultiMatcher,
    index::cache::Resume,
    sources::{AppendObserver, ConversationLinks, PrefixCheck, Source},
};
use rusqlite::Connection;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::Instant,
};

pub(super) fn diagnostic(
    agent: Agent,
    source: Option<String>,
    code: &str,
    message: &str,
) -> Diagnostic {
    Diagnostic {
        agent: Some(agent),
        source,
        code: code.into(),
        message: message.into(),
    }
}

#[derive(PartialEq, Eq)]
struct Stat {
    identity: (u64, u64),
    size: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

fn stat(path: &Path) -> Option<Stat> {
    fs::symlink_metadata(path)
        .ok()
        .filter(fs::Metadata::is_file)
        .map(|m| Stat {
            identity: (m.dev(), m.ino()),
            size: m.len(),
            modified: (m.mtime(), m.mtime_nsec()),
            changed: (m.ctime(), m.ctime_nsec()),
        })
}

fn stable(before: &Stat, after: Option<&Stat>) -> bool {
    after.is_some_and(|after| {
        before.identity == after.identity && (after.size > before.size || after == before)
    })
}

enum Outcome {
    Stable {
        complete: bool,
        diagnostics: Vec<Diagnostic>,
    },
    Changed,
    Failed,
    Rejected,
    Excluded {
        changed: bool,
    },
}

/// One read of a session. `hold` is for `ParseCheck::holding`.
#[derive(Clone, Copy)]
struct Reading<'a> {
    raw: &'a RawSession,
    resume: Option<&'a Resume>,
    hold: bool,
}

pub(super) struct Verified {
    pub(super) parsed: ParsedSession,
    state: Option<SourceState>,
}

pub(super) enum ParseCheck {
    Verified(Box<Verified>),
    Inconsistent,
    Excluded,
}

impl ParseCheck {
    /// With `hold`, a result that asks for a recheck counts as failed, because the stored one is kept
    /// instead.
    pub(super) fn holding(self, hold: bool) -> Self {
        match self {
            Self::Verified(verified) if hold && verified.parsed.recheck => Self::Inconsistent,
            check => check,
        }
    }
}

pub(super) fn parse_checked(
    reader: &dyn Source,
    raw: &RawSession,
    resume: Option<&Resume>,
    persist: bool,
    visit: &mut dyn FnMut(crate::Entry) -> Result<()>,
) -> Result<ParseCheck> {
    let path = reader.transcript(raw);
    let before = path.and_then(stat);
    if path.is_some() && before.is_none() {
        return Ok(ParseCheck::Inconsistent);
    }
    let options = resume.map(|r| r.state.options()).unwrap_or_default();
    let mut observer = resume.map_or_else(AppendObserver::default, |r| {
        AppendObserver::resume(&r.state, r.check)
    });
    let mut expected = options.start_index;
    let mut invalid = false;
    let result = reader.parse(
        raw,
        &options,
        if persist || resume.is_some() {
            Some(&mut observer)
        } else {
            None
        },
        &mut |entry| {
            if entry.index != expected || entry.session != raw.key {
                invalid = true;
                return Err(slugline::Error::InvalidArgument(
                    "source emitted an unexpected entry".into(),
                ));
            }
            expected += 1;
            visit(entry).map_err(|error| slugline::Error::Callback(Box::new(error)))
        },
    );
    let mut parsed = match result {
        Ok(parsed) => parsed,
        Err(error @ slugline::Error::Callback(_)) => return Err(error.into()),
        Err(slugline::Error::Excluded(_)) => return Ok(ParseCheck::Excluded),
        Err(_) => return Ok(ParseCheck::Inconsistent),
    };
    if invalid
        || parsed.session.key != raw.key
        || parsed.session.source != raw.source
        || path
            .zip(before)
            .is_some_and(|(path, before)| !stable(&before, stat(path).as_ref()))
    {
        return Ok(ParseCheck::Inconsistent);
    }
    if !parsed.complete && parsed.diagnostics.is_empty() {
        parsed.diagnostics.push(diagnostic(
            raw.key.agent,
            Some(raw.source.clone()),
            "partial_source",
            "Source parsing was incomplete",
        ));
    }
    let state = if persist {
        observer
            .finish(&parsed)
            .map(SourceState::Append)
            .or_else(|| {
                parsed
                    .content_hash
                    .take()
                    .map(|sha256| SourceState::Content { sha256 })
            })
    } else {
        None
    };
    Ok(ParseCheck::Verified(Box::new(Verified { parsed, state })))
}

fn ingest_once(
    Reading {
        raw,
        resume: checkpoint,
        hold,
    }: Reading<'_>,
    index: &IndexSession,
    writer: &mut Writer,
    source: &dyn Source,
    generation: i64,
    matcher: &mut Option<MultiMatcher<'_>>,
) -> Result<Outcome> {
    let coverage = writer.coverage;
    let namespace = index.namespace_for(raw.key.agent);
    let transaction = writer.connection.savepoint()?;
    let resume = checkpoint.map(|resume| resume.state.entries);
    if resume.is_none() && writer.cleared.tracks_drops(&index.context) {
        let replaced = store::replaced(&transaction, namespace, raw)?;
        if !replaced.is_empty() {
            let seen = BTreeSet::from([raw.source.clone()]);
            writer.cleared.record_drops(
                &index.context,
                &index.matcher_roots,
                Some(matcher),
                &replaced,
                &seen,
            )?;
        }
    }
    let earlier = if resume.is_none()
        && raw.key.agent == Agent::Antigravity
        && writer.cleared.tracks_drops(&index.context)
    {
        let judged = store::judged_under(&transaction, namespace, raw)?;
        Some((store::text(&transaction, namespace, raw)?, judged))
    } else {
        None
    };
    prepare_rows(&transaction, index, raw, resume, generation)?;
    let parsed = match parse_checked(source, raw, checkpoint, true, &mut |entry| {
        store::entry(&transaction, namespace, raw, &entry, coverage)
    })?
    .holding(hold)
    {
        ParseCheck::Verified(verified) => *verified,
        ParseCheck::Excluded => {
            return Ok(Outcome::Excluded {
                changed: source.drifted(raw),
            });
        }
        ParseCheck::Inconsistent => {
            return Ok(if source.drifted(raw) {
                Outcome::Changed
            } else if resume.is_some() {
                Outcome::Rejected
            } else {
                Outcome::Failed
            });
        }
    };
    if let Some((text, judged)) = earlier
        && !parsed.parsed.complete
        && text.is_lost_in(&store::text(&transaction, namespace, raw)?)
    {
        writer.cleared.admit_unjudged(matcher, judged.as_ref())?;
    }
    if let Some(parent) = &parsed.parsed.session.parent {
        writer.cleared.admit_parent(
            &index.context,
            &index.matcher_roots,
            matcher,
            parent,
            &raw.source,
        )?;
    }
    let outcome = record(
        &transaction,
        index,
        raw,
        parsed,
        resume.is_some(),
        generation,
    )?;
    if matches!(outcome, Outcome::Stable { .. }) {
        transaction.commit()?;
    }
    Ok(outcome)
}

fn prepare_rows(
    connection: &Connection,
    index: &IndexSession,
    raw: &RawSession,
    resume: Option<u64>,
    generation: i64,
) -> Result<()> {
    store::source(
        connection,
        index,
        raw,
        SourceStatus::Pending,
        &[],
        generation,
        None,
    )?;
    let namespace = index.namespace_for(raw.key.agent);
    resume.map_or_else(
        || store::delete_session(connection, namespace, raw).map(drop),
        |entries| store::truncate(connection, namespace, raw, entries),
    )
}

fn record(
    connection: &Connection,
    index: &IndexSession,
    raw: &RawSession,
    Verified { parsed, state }: Verified,
    resumed: bool,
    generation: i64,
) -> Result<Outcome> {
    let complete = parsed.complete && parsed.diagnostics.is_empty();
    let namespace = index.namespace_for(raw.key.agent);
    if !resumed {
        store::session(connection, namespace, raw, &parsed.session)?;
    } else if !store::update_session(connection, namespace, raw, &parsed.session)? {
        return Ok(Outcome::Rejected);
    }
    let status = match (complete, parsed.recheck) {
        (_, true) => SourceStatus::Recheck,
        (true, false) => SourceStatus::Fresh,
        (false, false) => SourceStatus::Partial,
    };
    let state = state.or_else(|| store::partial_state(raw.key.agent, status));
    store::source(
        connection,
        index,
        raw,
        status,
        &parsed.diagnostics,
        generation,
        state.as_ref(),
    )?;
    Ok(Outcome::Stable {
        complete,
        diagnostics: parsed.diagnostics,
    })
}

pub(super) fn full(
    index: &mut IndexSession,
    agents: &BTreeSet<Agent>,
    options: &RefreshOptions<'_>,
    readers: Vec<Box<dyn Source>>,
) -> Result<Refreshed> {
    let mut writer = index
        .writer(options.wait, options.observer)?
        .ok_or(Error::IndexBusy)?;
    let started = Instant::now();
    writer.persist_coverage()?;
    let target = index.context.coverage;
    if writer.coverage != target || writer.pending.is_some() {
        store::rebuild_documents(
            &mut writer.connection,
            target,
            &mut |entries, total_entries| {
                emit(
                    options.observer,
                    RefreshEvent::Rebuilding(Rebuild {
                        entries,
                        total_entries,
                    }),
                );
            },
        )?;
        writer.coverage = target;
        writer.pending = None;
    }
    let result = write(index, &mut writer, agents, readers, options, started)?;
    index.publish(writer, false, options.observer, scrub::Drops::Clear)?;
    Ok(result)
}

fn emit(observer: Option<&dyn Observer>, event: RefreshEvent) {
    if let Some(observer) = observer {
        observer.observe(event);
    }
}

fn elapsed_micros(started: Instant) -> u64 {
    started.elapsed().as_micros().try_into().unwrap_or(u64::MAX)
}

#[derive(Default)]
struct Ingested {
    parsed: u64,
    hashed: u64,
    micros: u64,
}

impl Ingested {
    const fn add(&mut self, micros: u64, work: Work) {
        self.micros = self.micros.saturating_add(micros);
        self.parsed = self.parsed.saturating_add(work.parsed());
        self.hashed = self.hashed.saturating_add(work.hashed);
    }

    fn observation(&self) -> Option<(u64, u64)> {
        estimate::observation(self.parsed, self.hashed, self.micros)
    }
}

enum Step {
    Reuse(Vec<Diagnostic>),
    Parse {
        work: Work,
        resume: Option<Box<Resume>>,
        /// The diagnostics of a stored result that stays if the session cannot be read now.
        stored: Option<Vec<Diagnostic>>,
    },
}

enum Inventory {
    Ready(Box<Discovery>, Vec<Step>),
    Released,
    Unavailable,
}

pub(super) struct Planned {
    source: Box<dyn Source>,
    inventory: Inventory,
    links: Vec<ConversationLinks>,
    matched: crate::Exclusions,
    reused_matched: store::ReusedMatches,
    pub(super) estimate: AgentEstimate,
}

impl Planned {
    fn defer(&self, index: &mut IndexSession) {
        let agent = self.estimate.agent;
        index.mark_stale(agent);
        if index.checks_ancestry(agent) {
            let mut observed = BTreeSet::new();
            if let Inventory::Ready(discovery, _) = &self.inventory {
                observed.extend(discovery.sessions.iter().map(|raw| raw.key.id.clone()));
            }
            index.deferred_antigravity = Some(observed);
        }
    }

    fn released(self) -> Self {
        match &self.inventory {
            Inventory::Ready(discovery, _)
                if discovery.sessions.iter().any(|raw| raw.snapshot.is_some()) =>
            {
                Self {
                    inventory: Inventory::Released,
                    ..self
                }
            }
            _ => self,
        }
    }
}

const fn spot_checked(cached: &CachedSource) -> bool {
    matches!(&cached.state, Some(SourceState::Append(state)) if state.spot_checked)
}

pub(super) fn unchanged(raw: &RawSession, cached: &CachedSource) -> bool {
    cached.key == raw.key
        && cached.dependencies == raw.dependencies
        && cached.fingerprint == raw.fingerprint
}

pub(super) fn reusable(raw: &RawSession, previous: &DiscoveryCache) -> bool {
    raw.snapshot.is_none()
        && previous.by_source.get(&raw.source).is_some_and(|cached| {
            unchanged(raw, cached) && !(previous.verify && spot_checked(cached))
        })
}

fn same_version(a: &RawSession, b: &RawSession) -> bool {
    a.key == b.key
        && a.source == b.source
        && a.dependencies == b.dependencies
        && a.fingerprint == b.fingerprint
}

/// Whether a stored result can answer after a failed read without another look at its session.
pub(super) fn keeps_unchecked(index: &IndexSession) -> bool {
    index.context.exclusions.is_empty()
}

/// Whether a stored result can answer after a failed read, given what the next inventory returns. A
/// session that changed or went missing could be hidden by now.
pub(super) fn keeps_stored(raw: &RawSession, live: Option<&RawSession>) -> bool {
    live.is_some_and(|live| same_version(raw, live))
}

pub(super) fn earlier_result_used(raw: &RawSession) -> Diagnostic {
    diagnostic(
        raw.key.agent,
        Some(raw.source.clone()),
        "source_unavailable",
        "Source could not be read again; the earlier result is used",
    )
}

pub(super) fn resume_state(
    raw: &RawSession,
    previous: &DiscoveryCache,
    recheck: &BTreeMap<String, CachedSource>,
) -> Option<AppendState> {
    let cached = previous
        .by_source
        .get(&raw.source)
        .or_else(|| recheck.get(&raw.source))?;
    match &cached.state {
        Some(SourceState::Append(append))
            if append.consumed > 0
                && cached.key == raw.key
                && cached.dependencies == raw.dependencies =>
        {
            Some(append.clone())
        }
        _ => None,
    }
}

const fn prefix_check(mode: RefreshMode) -> PrefixCheck {
    match mode {
        RefreshMode::Query => PrefixCheck::Ends,
        RefreshMode::Full => PrefixCheck::Whole,
    }
}

fn file_size(sizes: &mut BTreeMap<PathBuf, u64>, path: &Path) -> u64 {
    *sizes
        .entry(path.to_path_buf())
        .or_insert_with(|| fs::metadata(path).map_or(0, |m| m.len()))
}

pub(super) fn plan(
    index: &IndexSession,
    connection: &Connection,
    agents: &BTreeSet<Agent>,
    readers: Vec<Box<dyn Source>>,
    mode: RefreshMode,
) -> Result<Vec<Planned>> {
    let matcher = index.unpinned_matcher();
    readers
        .into_iter()
        .filter(|s| agents.is_empty() || agents.contains(&s.agent()))
        .map(|source| plan_agent(index, connection, source, mode, matcher.as_ref()))
        .collect()
}

fn steps(
    source: &dyn Source,
    discovery: &Discovery,
    cached: &store::Cached,
    recheck: &BTreeMap<String, CachedSource>,
    mode: RefreshMode,
) -> Vec<Step> {
    let sizes = estimate::Sizes::new(&discovery.sessions);
    let mut seen = BTreeSet::new();
    let complete = inventory_complete(source.agent(), discovery)
        && discovery
            .sessions
            .iter()
            .all(|raw| raw.key.agent == source.agent() && seen.insert(&raw.key.id));
    let mut lengths = BTreeMap::new();
    let mut size = |path: &Path| file_size(&mut lengths, path);
    discovery
        .sessions
        .iter()
        .map(|raw| {
            if cached.reusable(raw, complete) {
                Step::Reuse(cached.diagnostics_of(&raw.source))
            } else {
                let resume = cached.resume_state(raw, recheck, complete).map(|state| {
                    Box::new(Resume {
                        state,
                        check: prefix_check(mode),
                    })
                });
                Step::Parse {
                    work: sizes.work(raw, source.transcript(raw), resume.as_deref(), &mut size),
                    resume,
                    stored: cached
                        .is_outdated(raw, complete)
                        .then(|| cached.diagnostics_of(&raw.source)),
                }
            }
        })
        .collect()
}

fn plan_agent(
    index: &IndexSession,
    connection: &Connection,
    source: Box<dyn Source>,
    mode: RefreshMode,
    matcher: Option<&MultiMatcher<'_>>,
) -> Result<Planned> {
    let agent = source.agent();
    let mut cached = store::cache_with(connection, index, agent, matcher)?;
    cached.discovery.verify = mode == RefreshMode::Full;
    let recheck = store::rechecked(connection, index, agent)?;
    let lookup = cached.collecting_lookup();
    let mut hits = crate::Exclusions::default();
    let inventory = super::inventory(
        source.as_ref(),
        &index.context,
        &index.matcher_roots,
        matcher,
        Some(&lookup),
        None,
    )
    .map_or(Inventory::Unavailable, |inventory| {
        index.note_discovery(agent, &inventory);
        hits = inventory.matches.entries;
        let discovery = inventory.discovery;
        let steps = steps(source.as_ref(), &discovery, &cached, &recheck, mode);
        Inventory::Ready(Box::new(discovery), steps)
    });
    let parsed: Vec<Work> = match &inventory {
        Inventory::Ready(_, steps) => steps
            .iter()
            .filter_map(|step| match step {
                Step::Parse { work, .. } => Some(*work),
                Step::Reuse(_) => None,
            })
            .collect(),
        Inventory::Released | Inventory::Unavailable => Vec::new(),
    };
    let compact = store::throughput(connection, agent, Coverage::Compact)?;
    let full = store::throughput(connection, agent, Coverage::Full)?;
    let estimate = estimate::agent(
        agent,
        parsed.len() as u64,
        parsed.into_iter().sum(),
        |coverage| match coverage {
            Coverage::Compact => compact,
            Coverage::Full => full,
        },
    );
    let links = lookup.into_new_links();
    let reused_matched = std::mem::take(&mut cached.reused_matched);
    Ok(Planned {
        source,
        inventory,
        links,
        matched: hits,
        reused_matched,
        estimate,
    })
}

struct Tracker<'a> {
    progress: Progress,
    observer: Option<&'a dyn Observer>,
}

impl<'a> Tracker<'a> {
    fn start(observer: Option<&'a dyn Observer>, progress: Progress) -> Self {
        let tracker = Self { progress, observer };
        tracker.emit(RefreshEvent::Started(progress));
        tracker
    }

    fn emit(&self, event: RefreshEvent) {
        emit(self.observer, event);
    }

    fn advance(&mut self, bytes: u64) {
        self.progress = self.progress.advanced(bytes);
        self.emit(RefreshEvent::Advanced(self.progress));
    }

    const fn replan(&mut self, before: &AgentEstimate, after: &AgentEstimate) {
        self.progress = self.progress.replanned(
            (before.sessions, before.bytes),
            (after.sessions, after.bytes),
        );
    }

    fn finish(&self) {
        self.emit(RefreshEvent::Finished(self.progress));
    }
}

pub(super) struct Admitted {
    planned: Vec<Planned>,
    pub(super) over_limit: Vec<Planned>,
    pub(super) diagnostics: Vec<Diagnostic>,
    /// Nothing may be built, and no agent has an earlier state to answer from.
    pub(super) unavailable: bool,
}

/// Lets agents keep their last state.
pub(super) fn defer(index: &mut IndexSession, plans: &[Planned]) -> BTreeSet<Agent> {
    for plan in plans {
        plan.defer(index);
    }
    plans.iter().map(|plan| plan.estimate.agent).collect()
}

/// Applies the build limit.
pub(super) fn admit(
    index: &IndexSession,
    connection: &Connection,
    planned: Vec<Planned>,
    (coverage, coverage_locked): (Coverage, bool),
    build: BuildPolicy,
) -> Result<Admitted> {
    let estimates: Vec<_> = planned.iter().map(|p| p.estimate.clone()).collect();
    let decision = estimate::gate(&estimates, coverage, build, &mut |agent| {
        store::has_published(connection, index.namespace_for(agent), agent)
    })?;
    let (admitted, required) = match decision {
        Gate::Build(admitted) => (admitted, None),
        Gate::Abort(agents) => {
            return Err(Error::IndexRequired(Box::new(JobEstimate {
                agents,
                coverage,
                coverage_locked,
            })));
        }
        Gate::Skip(pending) => (BTreeSet::new(), Some(pending)),
    };
    let (planned, over_limit): (Vec<_>, Vec<_>) = planned
        .into_iter()
        .partition(|p| admitted.contains(&p.estimate.agent));
    let unavailable = required.is_some();
    let required = required.unwrap_or_else(|| {
        over_limit
            .iter()
            .map(|plan| plan.estimate.clone())
            .collect()
    });
    Ok(Admitted {
        planned,
        over_limit,
        diagnostics: required
            .iter()
            .map(|estimate| estimate::required(estimate, coverage))
            .collect(),
        unavailable,
    })
}

pub(super) fn write(
    index: &mut IndexSession,
    writer: &mut Writer,
    agents: &BTreeSet<Agent>,
    readers: Vec<Box<dyn Source>>,
    options: &RefreshOptions<'_>,
    started: Instant,
) -> Result<Refreshed> {
    let coverage = writer.coverage;
    let seq = store::begin_run(&mut writer.connection)?;
    writer.cleared.advance(seq)?;
    writer.cleared.save_drops(&writer.connection)?;
    // Sequence zero prevents a query without exclusions from reusing this refresh.
    let seq = if index.context.exclusions.is_empty() {
        seq
    } else {
        0
    };
    let planned = plan(index, &writer.connection, agents, readers, options.mode)?;
    let Admitted {
        planned,
        over_limit,
        mut diagnostics,
        unavailable,
    } = admit(
        index,
        &writer.connection,
        planned,
        (coverage, writer.locked),
        options.build,
    )?;
    defer(index, &over_limit);
    drop(over_limit);
    if unavailable {
        return Ok(Refreshed {
            status: super::skipped(diagnostics, started),
            rows: Rows::Unavailable,
        });
    }
    let planned: Vec<_> = planned
        .into_iter()
        .enumerate()
        .map(|(position, p)| if position == 0 { p } else { p.released() })
        .collect();
    let mut tracker = Tracker::start(
        options.observer,
        Progress::new(
            planned.iter().map(|p| p.estimate.sessions).sum(),
            planned.iter().map(|p| p.estimate.bytes).sum(),
        ),
    );
    let mut stats = IndexStats::default();
    if !planned.is_empty() {
        store::record_policy(&writer.connection, &index.context.exclusions)?;
    }
    for planned in planned {
        let agent = planned.source.agent();
        index.mark_refreshing(agent);
        let planned = if matches!(planned.inventory, Inventory::Released) {
            index.clear_match_cache();
            let matcher = index.unpinned_matcher();
            let replanned = plan_agent(
                index,
                &writer.connection,
                planned.source,
                options.mode,
                matcher.as_ref(),
            )?;
            tracker.replan(&planned.estimate, &replanned.estimate);
            replanned
        } else {
            planned
        };
        let (found, totals) = refresh_agent(index, writer, planned, seq, &mut tracker)?;
        stats = combined(&stats, &totals);
        diagnostics.extend(found);
        index.mark_refreshed(agent);
    }
    store::prune_policies(&writer.connection)?;
    store::prune_policy_matches(&writer.connection)?;
    if !writer.must_clear(&index.context) {
        schema::reclaim(&writer.connection)?;
    }
    tracker.finish();
    stats.elapsed_ms = started.elapsed().as_millis().try_into().unwrap_or(u64::MAX);
    Ok(Refreshed::indexed(Envelope {
        version: 1,
        incomplete: !diagnostics.is_empty(),
        diagnostics,
        data: Some(stats),
    }))
}

fn refresh_agent(
    index: &IndexSession,
    writer: &mut Writer,
    planned: Planned,
    seq: i64,
    tracker: &mut Tracker<'_>,
) -> Result<(Vec<Diagnostic>, IndexStats)> {
    let source = planned.source.as_ref();
    let agent = source.agent();
    let namespace = index.namespace_for(agent);
    let Inventory::Ready(discovery, steps) = planned.inventory else {
        let failed = vec![diagnostic(
            agent,
            None,
            "source_unavailable",
            "Selected source could not be enumerated",
        )];
        if index.checks_ancestry(agent) {
            let transaction = writer.connection.transaction()?;
            store::next_generation(&transaction, namespace, agent)?;
            store::publish_run(&transaction, namespace, agent, false, &failed, seq)?;
            transaction.commit()?;
        } else {
            store::discovery_failed(&writer.connection, namespace, agent, &failed, seq)?;
        }
        return Ok((failed, IndexStats::default()));
    };
    let generation = store::next_generation(&writer.connection, namespace, agent)?;
    let run = ingest_agent(
        index,
        writer,
        source,
        (*discovery, steps),
        generation,
        CarriedMatches {
            hits: planned.matched,
            reused: planned.reused_matched,
        },
        tracker,
    )?;
    publish_agent(index, writer, agent, (generation, seq), run, planned.links)
}

const fn combined(total: &IndexStats, run: &IndexStats) -> IndexStats {
    IndexStats {
        discovered: total.discovered + run.discovered,
        reused: total.reused + run.reused,
        reparsed: total.reparsed + run.reparsed,
        removed: total.removed + run.removed,
        failed: total.failed + run.failed,
        elapsed_ms: total.elapsed_ms,
    }
}

pub(super) fn extend_diagnostics(
    target: &mut Vec<Diagnostic>,
    diagnostics: impl IntoIterator<Item = Diagnostic>,
) {
    for diagnostic in diagnostics {
        if !target.contains(&diagnostic) {
            target.push(diagnostic);
        }
    }
}

fn inventory_complete(agent: Agent, discovery: &Discovery) -> bool {
    discovery.complete_agents.contains(&agent) && discovery.diagnostics.is_empty()
}

pub(super) fn note_inventory(
    agent: Agent,
    discovery: &mut Discovery,
    diagnostics: &mut Vec<Diagnostic>,
) -> bool {
    let complete = inventory_complete(agent, discovery);
    if !complete && discovery.diagnostics.is_empty() {
        discovery.diagnostics.push(diagnostic(
            agent,
            None,
            "incomplete_inventory",
            "Selected source inventory is incomplete",
        ));
    }
    extend_diagnostics(diagnostics, std::mem::take(&mut discovery.diagnostics));
    extend_diagnostics(diagnostics, std::mem::take(&mut discovery.advisories));
    complete
}

struct AgentRun {
    diagnostics: Vec<Diagnostic>,
    enumeration_complete: bool,
    drifted_parse: bool,
    matched: crate::Exclusions,
    reused_matched: store::ReusedMatches,
    retries: BTreeMap<SessionKey, RawSession>,
    seen: BTreeSet<String>,
    reused: BTreeSet<String>,
    ingested: Ingested,
    stats: IndexStats,
}

impl AgentRun {
    fn note(&mut self, diagnostics: Vec<Diagnostic>) {
        extend_diagnostics(&mut self.diagnostics, diagnostics);
    }

    fn reuse(&mut self, source: String, diagnostics: Vec<Diagnostic>) {
        if let Some(carried) = self.reused_matched.take_for(&source) {
            self.matched = std::mem::take(&mut self.matched).union(carried);
        }
        self.reused.insert(source);
        self.stats.reused += 1;
        if !diagnostics.is_empty() {
            self.stats.failed += 1;
            self.note(diagnostics);
        }
    }

    fn record(
        &mut self,
        writer: &mut Writer,
        index: &IndexSession,
        raw: &RawSession,
        generation: i64,
        matcher: &mut Option<MultiMatcher<'_>>,
        (work, result): (Work, Attempt),
    ) -> Result<()> {
        match result.outcome {
            Outcome::Stable {
                complete,
                diagnostics,
            } => {
                let work = if result.resumed {
                    work
                } else {
                    work.reparsed()
                };
                self.ingested.add(result.micros, work);
                self.stats.reparsed += 1;
                if !complete {
                    self.stats.failed += 1;
                }
                self.note(diagnostics);
            }
            Outcome::Changed | Outcome::Failed | Outcome::Rejected | Outcome::Excluded { .. } => {
                self.stats.failed += 1;
                let failed = diagnostic(
                    raw.key.agent,
                    Some(raw.source.clone()),
                    "source_unavailable",
                    "Source could not be parsed consistently; previous entries are excluded",
                );
                let transaction = writer.connection.savepoint()?;
                if index.checks_ancestry(raw.key.agent) {
                    drop_unread(index, &transaction, &mut writer.cleared, raw, matcher)?;
                }
                store::source(
                    &transaction,
                    index,
                    raw,
                    SourceStatus::Failed,
                    std::slice::from_ref(&failed),
                    generation,
                    None,
                )?;
                transaction.commit()?;
                extend_diagnostics(&mut self.diagnostics, [failed]);
            }
        }
        Ok(())
    }
}

struct Attempt {
    outcome: Outcome,
    resumed: bool,
    micros: u64,
}

fn attempt(
    reading: Reading<'_>,
    index: &IndexSession,
    writer: &mut Writer,
    source: &dyn Source,
    generation: i64,
    matcher: &mut Option<MultiMatcher<'_>>,
) -> Result<Attempt> {
    let timer = Instant::now();
    writer.cleared.admit(
        &index.context,
        &index.matcher_roots,
        matcher,
        &reading.raw.key,
        &reading.raw.dependencies,
    )?;
    let resumed = reading.resume.is_some();
    let outcome = ingest_once(reading, index, writer, source, generation, matcher)?;
    Ok(Attempt {
        outcome,
        resumed,
        micros: elapsed_micros(timer),
    })
}

enum RetryTarget<'a> {
    Single(&'a SessionKey),
    Batch(&'a mut BTreeMap<SessionKey, RawSession>),
    Full,
}

const fn key_bound_to_source(agent: Agent) -> bool {
    matches!(
        agent,
        Agent::Antigravity | Agent::Cursor | Agent::Devin | Agent::Opencode
    )
}

pub(super) fn rediscover(
    index: &IndexSession,
    source: &dyn Source,
    raw: &RawSession,
    diagnostics: &mut Vec<Diagnostic>,
    retries: Option<&mut BTreeMap<SessionKey, RawSession>>,
) -> (Option<RawSession>, bool) {
    let target = retries.map_or(RetryTarget::Single(&raw.key), RetryTarget::Batch);
    rediscover_with(index, source, raw, diagnostics, target, None)
}

fn rediscover_with(
    index: &IndexSession,
    source: &dyn Source,
    raw: &RawSession,
    diagnostics: &mut Vec<Diagnostic>,
    mut target: RetryTarget<'_>,
    matched: Option<&mut crate::Exclusions>,
) -> (Option<RawSession>, bool) {
    if let RetryTarget::Batch(candidates) = &mut target {
        if let Some(live) = candidates.remove(&raw.key)
            && same_version(&live, raw)
            && !source.drifted(&live)
        {
            return (Some(live), true);
        }
        candidates.retain(|key, _| key.agent != source.agent());
    }
    let key = match &target {
        RetryTarget::Single(key) => Some(*key),
        RetryTarget::Batch(_) | RetryTarget::Full => None,
    };
    index.clear_match_cache();
    let Ok(inventory) = super::inventory(
        source,
        &index.context,
        &index.matcher_roots,
        None,
        None,
        key,
    ) else {
        return (None, false);
    };
    if key.is_some() {
        index.note_target_discovery(&inventory);
    } else {
        index.note_discovery(source.agent(), &inventory);
    }
    if let Some(matched) = matched {
        *matched = std::mem::take(matched).union(inventory.matches.entries);
    }
    let mut discovery = inventory.discovery;
    let complete = note_inventory(source.agent(), &mut discovery, diagnostics);
    let found = key.map_or_else(
        || {
            discovery
                .sessions
                .iter()
                .position(|s| s.source == raw.source)
                .or_else(|| discovery.sessions.iter().position(|s| s.key == raw.key))
        },
        |key| {
            discovery
                .sessions
                .iter()
                .position(|s| s.key == *key && s.source == raw.source)
                .or_else(|| discovery.sessions.iter().position(|s| s.key == *key))
        },
    );
    let live = found.map(|i| discovery.sessions.swap_remove(i));
    if let RetryTarget::Batch(candidates) = target
        && complete
    {
        candidates.extend(
            discovery
                .sessions
                .into_iter()
                // The reader's drift check covers only the transcript when a title mark is present.
                .filter(|s| s.snapshot.is_none() && s.fingerprint.title_mark.is_none())
                .map(|s| (s.key.clone(), s)),
        );
    }
    (live, complete)
}

struct Settled {
    raw: RawSession,
    attempt: Attempt,
    changed_from: Option<String>,
    /// The diagnostics of the stored result that stays because the session could not be read.
    kept: Option<Vec<Diagnostic>>,
}

fn settle(
    index: &IndexSession,
    writer: &mut Writer,
    source: &dyn Source,
    (raw, resume, stored): (RawSession, Option<&Resume>, Option<Vec<Diagnostic>>),
    generation: i64,
    run: &mut AgentRun,
    matcher: &mut Option<MultiMatcher<'_>>,
) -> Result<Settled> {
    let reading = Reading {
        raw: &raw,
        resume,
        hold: stored.is_some(),
    };
    let first = attempt(reading, index, writer, source, generation, matcher)?;
    if matches!(first.outcome, Outcome::Stable { .. }) {
        return Ok(Settled {
            raw,
            attempt: first,
            changed_from: None,
            kept: None,
        });
    }
    let changed_from = matches!(
        first.outcome,
        Outcome::Changed | Outcome::Excluded { changed: true }
    )
    .then(|| raw.source.clone());
    let stored = stored.filter(|_| !matches!(first.outcome, Outcome::Excluded { .. }));
    if stored.is_some() && keeps_unchecked(index) {
        return Ok(Settled {
            raw,
            attempt: first,
            changed_from,
            kept: stored,
        });
    }
    let target = if matches!(first.outcome, Outcome::Rejected) {
        RetryTarget::Batch(&mut run.retries)
    } else if key_bound_to_source(source.agent()) {
        RetryTarget::Single(&raw.key)
    } else {
        RetryTarget::Full
    };
    let (live, complete) = rediscover_with(
        index,
        source,
        &raw,
        &mut run.diagnostics,
        target,
        Some(&mut run.matched),
    );
    run.enumeration_complete &= complete;
    *matcher = None;
    let stored = stored.filter(|_| keeps_stored(&raw, live.as_ref()));
    Ok(match live {
        Some(live) => {
            let changed_from = changed_from.or_else(|| {
                (raw.key != live.key || raw.source != live.source).then(|| raw.source.clone())
            });
            let reading = Reading {
                raw: &live,
                resume: None,
                hold: stored.is_some(),
            };
            let retry = attempt(reading, index, writer, source, generation, matcher)?;
            let unread = !matches!(
                retry.outcome,
                Outcome::Stable { .. } | Outcome::Excluded { .. }
            );
            let micros = first.micros.saturating_add(retry.micros);
            Settled {
                raw: live,
                attempt: Attempt { micros, ..retry },
                changed_from,
                kept: stored.filter(|_| unread),
            }
        }
        None => Settled {
            raw,
            attempt: first,
            changed_from,
            kept: None,
        },
    })
}

struct CarriedMatches {
    hits: crate::Exclusions,
    reused: store::ReusedMatches,
}

fn ingest_agent(
    index: &IndexSession,
    writer: &mut Writer,
    source: &dyn Source,
    (mut discovery, steps): (Discovery, Vec<Step>),
    generation: i64,
    carried: CarriedMatches,
    tracker: &mut Tracker<'_>,
) -> Result<AgentRun> {
    let agent = source.agent();
    let mut diagnostics = Vec::new();
    let enumeration_complete = note_inventory(agent, &mut discovery, &mut diagnostics);
    let mut run = AgentRun {
        diagnostics,
        enumeration_complete,
        drifted_parse: false,
        matched: carried.hits,
        reused_matched: carried.reused,
        retries: BTreeMap::new(),
        seen: BTreeSet::new(),
        reused: BTreeSet::new(),
        ingested: Ingested::default(),
        stats: IndexStats {
            discovered: discovery.sessions.len() as u64,
            ..IndexStats::default()
        },
    };
    let mut known;
    let mut matcher: Option<MultiMatcher<'_>> = None;
    let mut identities = BTreeSet::new();
    for (raw, step) in discovery.sessions.into_iter().zip(steps) {
        run.seen.insert(raw.source.clone());
        if raw.key.agent != agent || !identities.insert(raw.key.id.clone()) {
            if let Step::Parse { work, .. } = step {
                tracker.advance(work.parsed());
            }
            run.enumeration_complete = false;
            run.stats.failed += 1;
            run.diagnostics.push(diagnostic(
                agent,
                Some(raw.source),
                "duplicate_identity",
                "Source inventory contains an invalid or duplicate identity",
            ));
            continue;
        }
        let (work, resume, stored) = match step {
            Step::Reuse(diagnostics) => {
                run.reuse(raw.source, diagnostics);
                continue;
            }
            Step::Parse {
                work,
                resume,
                stored,
            } => (work, resume, stored),
        };
        if matcher.is_none() {
            drop(matcher);
            known = writer.cleared.tracked();
            matcher = Some(MultiMatcher::new(
                &known,
                &index.matcher_roots,
                &index.context.cwd,
            ));
        }
        let settled = settle(
            index,
            writer,
            source,
            (raw, resume.as_deref(), stored),
            generation,
            &mut run,
            &mut matcher,
        )?;
        if let Some(original) = settled.changed_from {
            run.enumeration_complete = false;
            run.diagnostics.push(diagnostic(
                agent,
                Some(original),
                "source_changed",
                "Source changed during refresh; inventory will be reconciled again",
            ));
            run.seen.insert(settled.raw.source.clone());
        }
        if agent == Agent::Antigravity
            && !index.context.exclusions.is_empty()
            && matches!(settled.attempt.outcome, Outcome::Stable { .. })
        {
            run.drifted_parse |= source.drifted(&settled.raw);
        }
        if let Some(mut diagnostics) = settled.kept {
            diagnostics.push(earlier_result_used(&settled.raw));
            run.reuse(settled.raw.source, diagnostics);
        } else {
            run.record(
                writer,
                index,
                &settled.raw,
                generation,
                &mut matcher,
                (work, settled.attempt),
            )?;
        }
        writer.cleared.save_drops(&writer.connection)?;
        tracker.advance(work.parsed());
    }
    Ok(run)
}

/// Removes the old text of a session that could not be read. Nothing serves it any more, and it can
/// belong to a conversation that is hidden by now.
fn drop_unread(
    index: &IndexSession,
    connection: &Connection,
    cleared: &mut scrub::Cleared,
    raw: &RawSession,
    matcher: &mut Option<MultiMatcher<'_>>,
) -> Result<()> {
    let namespace = index.namespace_for(raw.key.agent);
    if store::delete_session(connection, namespace, raw)? == 0 {
        return Ok(());
    }
    let judged = store::judged_under(connection, namespace, raw)?;
    cleared.admit_unjudged(matcher, judged.as_ref())?;
    if !scrub::may_exist(Path::new(&raw.source)) {
        let gone = store::DroppedRow {
            key: raw.key.clone(),
            dependencies: raw.dependencies.clone(),
            unseen_source: None,
        };
        cleared.record_drops(
            &index.context,
            &index.matcher_roots,
            Some(matcher),
            &[gone],
            &BTreeSet::new(),
        )?;
    }
    Ok(())
}

fn remove_vanished_links(
    index: &IndexSession,
    connection: &Connection,
    cleared: &mut scrub::Cleared,
) -> Result<()> {
    let namespace = index.namespace_for(Agent::Antigravity);
    let vanished = links::vanished(connection, namespace, scrub::may_exist)?;
    let dropped: Vec<_> = vanished
        .iter()
        .map(|(database, key)| store::DroppedRow {
            key: key.clone(),
            dependencies: vec![database.into()],
            unseen_source: None,
        })
        .collect();
    cleared.record_drops(
        &index.context,
        &index.matcher_roots,
        None,
        &dropped,
        &BTreeSet::new(),
    )?;
    links::remove(
        connection,
        vanished
            .keys()
            .map(|database| [namespace, database.as_str()]),
    )
}

fn store_links(
    index: &IndexSession,
    connection: &Connection,
    cleared: &mut scrub::Cleared,
    new: Vec<ConversationLinks>,
) -> Result<()> {
    let current = new.into_iter().filter(links::current).collect();
    let storable = scrub::storable(connection, index, current)?;
    cleared.admit_links(index, &storable)?;
    links::save(connection, &storable)
}

fn publish_agent(
    index: &IndexSession,
    writer: &mut Writer,
    agent: Agent,
    (generation, seq): (i64, i64),
    run: AgentRun,
    links: Vec<ConversationLinks>,
) -> Result<(Vec<Diagnostic>, IndexStats)> {
    let namespace = index.namespace_for(agent);
    let coverage = writer.coverage;
    let transaction = writer.connection.transaction()?;
    store::keep_reused(
        &transaction,
        namespace,
        &index.policy,
        agent,
        generation,
        &run.reused,
    )?;
    // What an incomplete run left out can be hidden, and is not served under this list anyway.
    let removed = if run.enumeration_complete || index.checks_ancestry(agent) {
        if writer.cleared.tracks_drops(&index.context) {
            let dropped = store::unlisted(&transaction, namespace, agent, generation)?;
            if dropped.is_empty() {
                0
            } else {
                writer.cleared.record_drops(
                    &index.context,
                    &index.matcher_roots,
                    None,
                    &dropped,
                    &run.seen,
                )?;
                hooks::reached("withdrawn");
                store::remove_unlisted(&transaction, namespace, agent, generation)?
            }
        } else {
            store::remove_unlisted(&transaction, namespace, agent, generation)?
        }
    } else {
        store::carry_forward(&transaction, namespace, agent, generation, &run.seen)?;
        0
    };
    if agent == Agent::Antigravity {
        if run.enumeration_complete {
            remove_vanished_links(index, &transaction, &mut writer.cleared)?;
        }
        store_links(index, &transaction, &mut writer.cleared, links)?;
        if run.enumeration_complete && !run.drifted_parse && !index.context.exclusions.is_empty() {
            store::record_policy_matches(
                &transaction,
                namespace,
                &index.policy,
                &index.context.exclusions,
                &run.matched,
            )?;
        }
    }
    let complete = run.enumeration_complete && run.diagnostics.is_empty();
    store::publish_run(
        &transaction,
        namespace,
        agent,
        complete,
        &run.diagnostics,
        seq,
    )?;
    if let Some((parsed, spent)) = run.ingested.observation() {
        store::observe(&transaction, agent, coverage, parsed, spent)?;
    }
    transaction.commit()?;
    hooks::reached("dropped");
    writer.cleared.save_drops(&writer.connection)?;
    hooks::reached("saved");
    Ok((
        run.diagnostics,
        IndexStats {
            removed,
            ..run.stats
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Context, Entry, SessionKey, sources,
        testing::{FAULTY_READS, context, context_at, devin_store, tells_of_kept_result},
    };
    use std::{
        fs,
        path::{Path, PathBuf},
        sync::atomic::{AtomicUsize, Ordering::Relaxed},
        sync::{Arc, Mutex, atomic::AtomicBool},
    };

    #[test]
    fn an_outdated_result_stays_until_its_session_can_be_read() {
        for case in FAULTY_READS {
            let (name, kept) = (case.name, case.kept);
            let dir = tempfile::tempdir().unwrap();
            let key: SessionKey = "antigravity:child".parse().unwrap();
            let (mut index, reader) = case.prepare(dir.path());
            let readers: Vec<Box<dyn Source>> = vec![Box::new(reader)];
            let agents = BTreeSet::from([Agent::Antigravity]);
            let done = index
                .refresh_from(
                    &agents,
                    &RefreshOptions::QUERY,
                    readers,
                    scrub::Drops::Clear,
                )
                .unwrap()
                .status;

            assert!(done.incomplete, "{name}");
            assert_eq!(index.session(&key).unwrap().is_some(), kept, "{name}");
            if !kept {
                continue;
            }
            let stats = done.data.unwrap();
            assert_eq!((stats.reused, stats.reparsed), (1, 0), "{name}");
            assert!(tells_of_kept_result(&done.diagnostics), "{name}");
            let mut texts = Vec::new();
            index
                .visit_entries(&key, &mut |entry| {
                    texts.push(entry.text);
                    Ok(())
                })
                .unwrap();
            assert_eq!(texts, ["native prompt"], "{name}");

            let again = index.refresh(&agents, &RefreshOptions::QUERY).unwrap();
            assert!(!again.incomplete, "{name}");
            assert_eq!(again.data.unwrap().reparsed, 1, "{name}");
        }
    }

    struct ChangingSource {
        reader: Box<dyn Source>,
        path: PathBuf,
        changes: usize,
        calls: Arc<AtomicUsize>,
        fail: bool,
    }

    impl Source for ChangingSource {
        fn agent(&self) -> Agent {
            self.reader.agent()
        }
        fn discover_with(
            &self,
            ctx: &slugline::DiscoveryContext,
            previous: Option<&dyn slugline::sources::DiscoveryLookup>,
        ) -> slugline::Result<Discovery> {
            self.reader.discover_with(ctx, previous)
        }
        fn inventory(
            &self,
            ctx: &slugline::DiscoveryContext,
            lookup: Option<&dyn slugline::sources::DiscoveryLookup>,
            key: Option<&SessionKey>,
        ) -> slugline::Result<slugline::Inventory> {
            self.reader.inventory(ctx, lookup, key)
        }
        fn parse(
            &self,
            raw: &RawSession,
            options: &slugline::sources::ParseOptions,
            observer: Option<&mut dyn slugline::sources::ParseObserver>,
            emit: &mut dyn FnMut(Entry) -> slugline::Result<()>,
        ) -> slugline::Result<ParsedSession> {
            let parsed = self.reader.parse(raw, options, observer, emit)?;
            self.calls.fetch_add(1, Relaxed);
            if self.calls.load(Relaxed) <= self.changes {
                write(
                    &self.path,
                    &format!("revision {}", self.calls.load(Relaxed)),
                );
            }
            if self.fail {
                Err(slugline::Error::InvalidArgument(
                    "synthetic parse failure".into(),
                ))
            } else {
                Ok(parsed)
            }
        }
        fn transcript<'a>(&self, raw: &'a RawSession) -> Option<&'a Path> {
            self.reader.transcript(raw)
        }
        fn drifted(&self, raw: &RawSession) -> bool {
            self.reader.drifted(raw)
        }
    }

    struct HookedSource {
        reader: Box<dyn Source>,
        hook: Box<dyn Fn() + Send + Sync>,
        calls: Arc<AtomicUsize>,
    }

    impl Source for HookedSource {
        fn agent(&self) -> Agent {
            self.reader.agent()
        }
        fn discover_with(
            &self,
            ctx: &slugline::DiscoveryContext,
            previous: Option<&dyn slugline::sources::DiscoveryLookup>,
        ) -> slugline::Result<Discovery> {
            self.reader.discover_with(ctx, previous)
        }
        fn inventory(
            &self,
            ctx: &slugline::DiscoveryContext,
            lookup: Option<&dyn slugline::sources::DiscoveryLookup>,
            key: Option<&SessionKey>,
        ) -> slugline::Result<slugline::Inventory> {
            self.reader.inventory(ctx, lookup, key)
        }
        fn parse(
            &self,
            raw: &RawSession,
            options: &slugline::sources::ParseOptions,
            observer: Option<&mut dyn slugline::sources::ParseObserver>,
            emit: &mut dyn FnMut(Entry) -> slugline::Result<()>,
        ) -> slugline::Result<ParsedSession> {
            let parsed = self.reader.parse(raw, options, observer, emit)?;
            self.calls.fetch_add(1, Relaxed);
            if self.calls.load(Relaxed) == 1 {
                (self.hook)();
            }
            Ok(parsed)
        }
        fn transcript<'a>(&self, raw: &'a RawSession) -> Option<&'a Path> {
            self.reader.transcript(raw)
        }
        fn drifted(&self, raw: &RawSession) -> bool {
            self.reader.drifted(raw)
        }
    }

    struct EditedDiscovery {
        reader: Box<dyn Source>,
        edit: Box<dyn Fn(slugline::Result<Discovery>) -> slugline::Result<Discovery> + Send + Sync>,
    }

    impl Source for EditedDiscovery {
        fn agent(&self) -> Agent {
            self.reader.agent()
        }
        fn discover_with(
            &self,
            ctx: &slugline::DiscoveryContext,
            previous: Option<&dyn slugline::sources::DiscoveryLookup>,
        ) -> slugline::Result<Discovery> {
            (self.edit)(self.reader.discover_with(ctx, previous))
        }
        fn parse(
            &self,
            raw: &RawSession,
            options: &slugline::sources::ParseOptions,
            observer: Option<&mut dyn slugline::sources::ParseObserver>,
            emit: &mut dyn FnMut(Entry) -> slugline::Result<()>,
        ) -> slugline::Result<ParsedSession> {
            self.reader.parse(raw, options, observer, emit)
        }
        fn transcript<'a>(&self, raw: &'a RawSession) -> Option<&'a Path> {
            self.reader.transcript(raw)
        }
        fn drifted(&self, raw: &RawSession) -> bool {
            self.reader.drifted(raw)
        }
    }

    fn rollout(text: &str) -> String {
        [
            serde_json::json!({"type":"session_meta","payload":{"id":"stable","source":"cli"}}),
            serde_json::json!({"type":"response_item","payload":{"type":"message","role":"user","content":text}}),
        ]
        .iter()
        .map(|r| r.to_string() + "\n")
        .collect()
    }

    fn run_sources(
        index: &mut IndexSession,
        agents: &BTreeSet<Agent>,
        readers: Vec<Box<dyn Source>>,
    ) -> Result<Envelope<IndexStats>> {
        Ok(index
            .refresh_from(agents, &RefreshOptions::QUERY, readers, scrub::Drops::Clear)?
            .status)
    }

    fn retry(
        ctx: &Context,
        hook: Box<dyn Fn() + Send + Sync>,
    ) -> (IndexSession, Envelope<IndexStats>) {
        let agents = BTreeSet::from([Agent::Codex]);
        let mut index = IndexSession::open(ctx).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let reader = HookedSource {
            reader: sources::source_for(&ctx.discovery(), Agent::Codex).unwrap(),
            hook,
            calls: Arc::clone(&calls),
        };
        let result = run_sources(&mut index, &agents, vec![Box::new(reader)]).unwrap();
        assert_eq!(calls.load(Relaxed), 2);
        (index, result)
    }

    fn texts(index: &IndexSession, key: &SessionKey) -> Vec<String> {
        let mut texts = Vec::new();
        index
            .visit_entries(key, &mut |e| {
                texts.push(e.text);
                Ok(())
            })
            .unwrap();
        texts
    }

    fn write(path: &Path, text: &str) {
        write_session(path, "stable", text);
    }

    fn line(id: &str, text: &str) -> String {
        serde_json::json!({"type":"user","sessionId":id,"message":text}).to_string() + "\n"
    }

    fn write_session(path: &Path, id: &str, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, line(id, text)).unwrap();
    }

    #[test]
    fn changing_source_retries_once_and_excludes_unstable_old_rows() {
        for changes in [1, 2] {
            let dir = tempfile::tempdir().unwrap();
            let ctx = context(dir.path());
            let path = ctx.roots.claude_projects.join("project/source.jsonl");
            write(&path, "original");
            let agents = BTreeSet::from([Agent::Claude]);
            let mut index = IndexSession::open(&ctx).unwrap();
            index.refresh(&agents, &RefreshOptions::QUERY).unwrap();
            append_line(&path, "before change");
            let calls = Arc::new(AtomicUsize::new(0));
            let reader = ChangingSource {
                reader: sources::source_for(&ctx.discovery(), Agent::Claude).unwrap(),
                path,
                changes,
                calls: Arc::clone(&calls),
                fail: false,
            };
            let result = run_sources(&mut index, &agents, vec![Box::new(reader)]).unwrap();
            assert!(result.incomplete);
            assert_eq!(calls.load(Relaxed), 2);
            let key = SessionKey {
                agent: Agent::Claude,
                id: "stable".into(),
            };
            let mut texts = Vec::new();
            index
                .visit_entries(&key, &mut |e| {
                    texts.push(e.text);
                    Ok(())
                })
                .unwrap();
            if changes == 1 {
                assert_eq!(texts, ["revision 1"]);
            } else {
                assert_eq!(texts, [] as [std::string::String; 0]);
                assert_eq!(
                    index
                        .connection
                        .query_row("SELECT text FROM entries", [], |r| r.get::<_, String>(0))
                        .unwrap(),
                    "original"
                );
            }
            assert!(
                !index
                    .refresh(&agents, &RefreshOptions::QUERY)
                    .unwrap()
                    .incomplete
            );
            index.verify_integrity().unwrap();
        }
    }

    #[test]
    fn parser_failure_rolls_back_streamed_entries_and_excludes_prior_rows() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        let path = ctx.roots.claude_projects.join("project/source.jsonl");
        write(&path, "original");
        let agents = BTreeSet::from([Agent::Claude]);
        let mut index = IndexSession::open(&ctx).unwrap();
        index.refresh(&agents, &RefreshOptions::QUERY).unwrap();
        write(&path, "replacement");
        let reader = ChangingSource {
            reader: sources::source_for(&ctx.discovery(), Agent::Claude).unwrap(),
            path,
            changes: 0,
            calls: Arc::new(AtomicUsize::new(0)),
            fail: true,
        };
        let failed = run_sources(&mut index, &agents, vec![Box::new(reader)]).unwrap();
        assert!(failed.incomplete);
        assert_eq!(failed.data.unwrap().failed, 1);
        assert_eq!(
            index
                .connection
                .query_row("SELECT text FROM entries", [], |r| r.get::<_, String>(0))
                .unwrap(),
            "original"
        );
        assert!(
            index
                .session(&SessionKey {
                    agent: Agent::Claude,
                    id: "stable".into()
                })
                .unwrap()
                .is_none()
        );
        index.verify_integrity().unwrap();
    }

    #[test]
    fn old_text_that_was_not_judged_is_cleared_after_a_failed_read() {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, _) = crate::testing::antigravity_store(dir.path());
        let path = ctx.roots.antigravity_data.join("conversations/child.db");
        let agents = BTreeSet::from([Agent::Antigravity]);
        let plain = ctx.clone().with_exclusions(crate::Exclusions::default());
        let mut index = IndexSession::open(&plain).unwrap();
        index.refresh(&agents, &RefreshOptions::QUERY).unwrap();
        drop(index);
        let mut index = IndexSession::open(&ctx).unwrap();
        let held = |index: &IndexSession| {
            index
                .connection
                .query_row("SELECT count(*) FROM entries", [], |r| r.get::<_, i64>(0))
                .unwrap()
        };
        assert_eq!(held(&index), 1);
        let file = fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(std::time::UNIX_EPOCH).unwrap();
        let reader = ChangingSource {
            reader: sources::source_for_in(
                &ctx.discovery(),
                Agent::Antigravity,
                &index.staging.path,
            )
            .unwrap(),
            path,
            changes: 0,
            calls: Arc::new(AtomicUsize::new(0)),
            fail: true,
        };

        let failed = run_sources(&mut index, &agents, vec![Box::new(reader)]).unwrap();

        assert_eq!(failed.data.unwrap().failed, 1, "{:?}", failed.diagnostics);
        assert_eq!(held(&index), 0);
        assert!(!crate::index::postings::holds_deleted(&index.connection).unwrap());
    }

    #[test]
    fn old_text_of_a_file_that_moved_to_a_listed_path_is_cleared() {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, summaries) = crate::testing::antigravity_store(dir.path());
        // The conversation is then gone for the second attempt, not found from its summary.
        Connection::open(summaries)
            .unwrap()
            .execute("DELETE FROM conversation_summaries", [])
            .unwrap();
        let path = ctx.roots.antigravity_data.join("conversations/child.db");
        let moved = dir.path().join("moved.db");
        let list = crate::Exclusions::new(BTreeSet::new(), [moved.clone()]).unwrap();
        let list = list.union(ctx.exclusions.clone());
        let ctx = ctx.with_exclusions(list);
        let agents = BTreeSet::from([Agent::Antigravity]);
        let mut index = IndexSession::open(&ctx).unwrap();
        index.refresh(&agents, &RefreshOptions::QUERY).unwrap();
        let file = fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(std::time::UNIX_EPOCH).unwrap();
        let reader = HookedSource {
            reader: sources::source_for_in(
                &ctx.discovery(),
                Agent::Antigravity,
                &index.staging.path,
            )
            .unwrap(),
            hook: Box::new({
                let path = path.clone();
                move || fs::rename(&path, &moved).unwrap()
            }),
            calls: Arc::new(AtomicUsize::new(0)),
        };
        let reader = ChangingSource {
            reader: Box::new(reader),
            path,
            changes: 0,
            calls: Arc::new(AtomicUsize::new(0)),
            fail: true,
        };

        let failed = run_sources(&mut index, &agents, vec![Box::new(reader)]).unwrap();

        assert_eq!(failed.data.unwrap().failed, 1, "{:?}", failed.diagnostics);

        let held: i64 = index
            .connection
            .query_row("SELECT count(*) FROM entries", [], |r| r.get(0))
            .unwrap();
        assert_eq!(held, 0);
        assert!(!crate::index::postings::holds_deleted(&index.connection).unwrap());
    }

    struct RejectedResume {
        reader: Box<dyn Source>,
        fallback: bool,
        resumed: Arc<AtomicBool>,
    }

    impl Source for RejectedResume {
        fn agent(&self) -> Agent {
            self.reader.agent()
        }
        fn discover_with(
            &self,
            ctx: &slugline::DiscoveryContext,
            previous: Option<&dyn slugline::sources::DiscoveryLookup>,
        ) -> slugline::Result<Discovery> {
            self.reader.discover_with(ctx, previous)
        }
        fn parse(
            &self,
            raw: &RawSession,
            options: &slugline::sources::ParseOptions,
            observer: Option<&mut dyn slugline::sources::ParseObserver>,
            emit: &mut dyn FnMut(Entry) -> slugline::Result<()>,
        ) -> slugline::Result<ParsedSession> {
            if options.start_offset != 0 {
                self.resumed.store(true, Relaxed);
                self.reader.parse(raw, options, observer, emit)?;
                return Err(slugline::Error::InvalidArgument(
                    "synthetic resume rejection".into(),
                ));
            }
            if self.fallback {
                self.reader.parse(raw, options, observer, emit)
            } else {
                Err(slugline::Error::InvalidArgument(
                    "synthetic parse failure".into(),
                ))
            }
        }
        fn transcript<'a>(&self, raw: &'a RawSession) -> Option<&'a Path> {
            self.reader.transcript(raw)
        }
        fn drifted(&self, raw: &RawSession) -> bool {
            self.reader.drifted(raw)
        }
    }

    type Rows = (Vec<(i64, i64, String)>, Vec<(i64, Option<i64>, String)>);

    fn rows(index: &IndexSession) -> Rows {
        let connection = &index.connection;
        let entries = connection
            .prepare("SELECT rowid,entry_index,text FROM entries ORDER BY rowid")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let documents = connection
            .prepare(
                "SELECT document_id,entry_index,kind FROM search_documents ORDER BY document_id",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        (entries, documents)
    }

    fn indexed(index: &IndexSession, key: &SessionKey) -> (Option<crate::Session>, Vec<Entry>) {
        let mut entries = Vec::new();
        index
            .visit_entries(key, &mut |e| {
                entries.push(e);
                Ok(())
            })
            .unwrap();
        (index.session(key).unwrap(), entries)
    }

    fn learned(index: &IndexSession) -> Option<(u64, u64)> {
        store::throughput(&index.connection, Agent::Claude, crate::Coverage::Compact).unwrap()
    }

    #[test]
    fn failed_ingests_leave_the_learned_rate_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        let path = ctx.roots.claude_projects.join("project/source.jsonl");
        let large = "large text ".repeat(100_000);
        write(&path, &large);
        let agents = BTreeSet::from([Agent::Claude]);
        let mut index = IndexSession::open(&ctx).unwrap();
        index.refresh(&agents, &RefreshOptions::QUERY).unwrap();
        let before = learned(&index);
        assert!(before.is_some());
        for revision in ["first", "second"] {
            write(&path, &format!("{revision} {large}"));
            let reader = ChangingSource {
                reader: sources::source_for(&ctx.discovery(), Agent::Claude).unwrap(),
                path: path.clone(),
                changes: 0,
                calls: Arc::new(AtomicUsize::new(0)),
                fail: true,
            };
            let result = run_sources(&mut index, &agents, vec![Box::new(reader)]).unwrap();
            assert_eq!(result.data.unwrap().failed, 1);
            assert_eq!(learned(&index), before);
        }
    }

    #[test]
    fn a_local_write_failure_escapes_the_reader_callback() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        write(
            &ctx.roots.claude_projects.join("project/source.jsonl"),
            "original",
        );
        let reader = sources::source_for(&ctx.discovery(), Agent::Claude).unwrap();
        let found = reader.discover(&ctx.discovery()).unwrap();
        let result = parse_checked(reader.as_ref(), &found.sessions[0], None, true, &mut |_| {
            Err(Error::Sqlite(rusqlite::Error::InvalidQuery))
        });
        assert!(matches!(
            result,
            Err(Error::Sqlite(rusqlite::Error::InvalidQuery))
        ));
    }

    #[test]
    fn rejected_resume_fallback_records_the_full_source_size() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        let path = ctx.roots.claude_projects.join("project/source.jsonl");
        write(&path, &"large text ".repeat(100_000));
        let agents = BTreeSet::from([Agent::Claude]);
        let mut index = IndexSession::open(&ctx).unwrap();
        index.refresh(&agents, &RefreshOptions::QUERY).unwrap();
        let (bytes, _) = learned(&index).unwrap();
        fs::write(
            &path,
            fs::read_to_string(&path).unwrap() + &line("stable", "appended"),
        )
        .unwrap();
        let resumed = Arc::new(AtomicBool::new(false));
        let reader = RejectedResume {
            reader: sources::source_for(&ctx.discovery(), Agent::Claude).unwrap(),
            fallback: true,
            resumed: Arc::clone(&resumed),
        };
        let result = run_sources(&mut index, &agents, vec![Box::new(reader)]).unwrap();
        assert!(resumed.load(Relaxed));
        assert_eq!(result.data.unwrap().reparsed, 1);
        let (after, _) = learned(&index).unwrap();
        assert_eq!(after - bytes, fs::metadata(&path).unwrap().len());
    }

    #[test]
    fn rejected_resume_rolls_back_its_writes() {
        for fallback in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let ctx = context(dir.path());
            let path = ctx.roots.claude_projects.join("project/source.jsonl");
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let title = serde_json::json!({"type":"custom-title","customTitle":"Native"});
            fs::write(&path, line("stable", "original") + &format!("{title}\n")).unwrap();
            let agents = BTreeSet::from([Agent::Claude]);
            let mut index = IndexSession::open(&ctx).unwrap();
            index.refresh(&agents, &RefreshOptions::QUERY).unwrap();
            let before = rows(&index);
            assert!(before.1.iter().any(|(_, entry, _)| entry.is_none()));
            fs::write(
                &path,
                fs::read_to_string(&path).unwrap() + &line("stable", "appended"),
            )
            .unwrap();
            let resumed = Arc::new(AtomicBool::new(false));
            let reader = RejectedResume {
                reader: sources::source_for(&ctx.discovery(), Agent::Claude).unwrap(),
                fallback,
                resumed: Arc::clone(&resumed),
            };
            let result = run_sources(&mut index, &agents, vec![Box::new(reader)]).unwrap();
            assert!(resumed.load(Relaxed));
            let key = stable_key(Agent::Claude);
            if fallback {
                assert_eq!(codes(&result), [] as [&str; 0]);
                let cold = context_at(dir.path())
                    .index_dir(dir.path().join("cold"))
                    .build();
                let mut other = IndexSession::open(&cold).unwrap();
                other.refresh(&agents, &RefreshOptions::QUERY).unwrap();
                assert_eq!(indexed(&index, &key), indexed(&other, &key));
            } else {
                assert_eq!(codes(&result), ["source_unavailable"]);
                assert_eq!(rows(&index), before);
            }
            index.verify_integrity().unwrap();
        }
    }

    #[test]
    fn compressed_rollout_decompressed_mid_refresh_retries_at_the_plain_path() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        let plain = ctx
            .roots
            .codex_sessions
            .join("2026/11/01/rollout-stable.jsonl");
        let zst = plain.with_extension("jsonl.zst");
        fs::create_dir_all(plain.parent().unwrap()).unwrap();
        fs::write(
            &zst,
            ruzstd::encoding::compress_to_vec(
                rollout("compressed text").as_bytes(),
                ruzstd::encoding::CompressionLevel::Fastest,
            ),
        )
        .unwrap();
        let (swap_plain, swap_zst) = (plain.clone(), zst);
        let (mut index, result) = retry(
            &ctx,
            Box::new(move || {
                fs::write(&swap_plain, rollout("compressed text")).unwrap();
                fs::remove_file(&swap_zst).unwrap();
            }),
        );
        let codes: Vec<_> = result.diagnostics.iter().map(|d| d.code.as_str()).collect();
        assert_eq!(codes, ["source_changed"]);
        assert_eq!(result.data.unwrap().failed, 0);
        let key = SessionKey {
            agent: Agent::Codex,
            id: "stable".into(),
        };
        let session = index.session(&key).unwrap().unwrap();
        assert_eq!(session.source, plain.to_string_lossy());
        assert_eq!(texts(&index, &key), ["compressed text"]);
        let count: i64 = index
            .connection
            .query_row("SELECT count(*) FROM sessions", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1);
        let agents = BTreeSet::from([Agent::Codex]);
        assert!(
            !index
                .refresh(&agents, &RefreshOptions::QUERY)
                .unwrap()
                .incomplete
        );
        index.verify_integrity().unwrap();
    }

    #[test]
    fn moved_source_retries_at_the_live_copy_of_its_key() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        let first = ctx.roots.codex_sessions.join("rollout-first.jsonl");
        let moved = ctx.roots.codex_sessions.join("rollout-moved.jsonl");
        let archived = ctx
            .roots
            .codex_archived_sessions
            .join("rollout-archived.jsonl");
        fs::create_dir_all(&ctx.roots.codex_sessions).unwrap();
        fs::create_dir_all(&ctx.roots.codex_archived_sessions).unwrap();
        fs::write(&first, rollout("live text")).unwrap();
        let (from, to, copy) = (first, moved.clone(), archived);
        let (index, result) = retry(
            &ctx,
            Box::new(move || {
                fs::rename(&from, &to).unwrap();
                std::thread::sleep(std::time::Duration::from_millis(20));
                fs::write(&copy, rollout("archived text")).unwrap();
            }),
        );
        assert_eq!(result.data.unwrap().failed, 0);
        let key = SessionKey {
            agent: Agent::Codex,
            id: "stable".into(),
        };
        let session = index.session(&key).unwrap().unwrap();
        assert_eq!(session.source, moved.to_string_lossy());
        assert!(!session.archived);
        assert_eq!(texts(&index, &key), ["live text"]);
    }

    fn hooked(
        index: &mut IndexSession,
        reader: Box<dyn Source>,
        hook: Box<dyn Fn() + Send + Sync>,
    ) -> (Envelope<IndexStats>, usize) {
        let agents = BTreeSet::from([reader.agent()]);
        let calls = Arc::new(AtomicUsize::new(0));
        let reader = HookedSource {
            reader,
            hook,
            calls: Arc::clone(&calls),
        };
        let result = run_sources(index, &agents, vec![Box::new(reader)]).unwrap();
        (result, calls.load(Relaxed))
    }

    fn codes(result: &Envelope<IndexStats>) -> Vec<&str> {
        result.diagnostics.iter().map(|d| d.code.as_str()).collect()
    }

    fn keys(index: &IndexSession) -> Vec<String> {
        let mut keys = Vec::new();
        index
            .visit_sessions(&mut |s| {
                keys.push(format!("{}:{}", s.key.agent, s.key.id));
                Ok(())
            })
            .unwrap();
        keys
    }

    fn staged(index: &IndexSession, agent: Agent) -> Box<dyn Source> {
        sources::registry_in(&index.context.discovery(), &index.staging.path)
            .into_iter()
            .find(|s| s.agent() == agent)
            .unwrap()
    }

    fn stable_key(agent: Agent) -> SessionKey {
        SessionKey {
            agent,
            id: "stable".into(),
        }
    }

    fn replace(path: &Path, contents: &str) {
        let replacement = path.with_extension("replacement");
        fs::write(&replacement, contents).unwrap();
        fs::rename(replacement, path).unwrap();
    }

    #[test]
    fn codex_key_changed_after_discovery_retries_through_the_title_aware_drift_check() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        let path = ctx.roots.codex_sessions.join("rollout-stable.jsonl");
        fs::create_dir_all(&ctx.roots.codex_sessions).unwrap();
        fs::write(&path, rollout("original text")).unwrap();
        fs::write(
            &ctx.roots.codex_session_index,
            "{\"id\":\"stable\",\"thread_name\":\"Named\"}\n",
        )
        .unwrap();
        let mut index = IndexSession::open(&ctx).unwrap();
        let reader = sources::source_for(&ctx.discovery(), Agent::Codex).unwrap();
        let discovered = reader
            .discover_with(&ctx.discovery(), Some(&DiscoveryCache::default()))
            .unwrap();
        assert!(!reader.drifted(&discovered.sessions[0]));
        let edits = AtomicUsize::new(0);
        let reader = EditedDiscovery {
            reader,
            edit: Box::new(move |discovery| {
                edits.fetch_add(1, Relaxed);
                if edits.load(Relaxed) == 1 {
                    fs::write(
                        &path,
                        "{\"type\":\"session_meta\",\"payload\":{\"id\":\"renamed\"}}\n",
                    )
                    .unwrap();
                }
                discovery
            }),
        };
        let agents = BTreeSet::from([Agent::Codex]);
        let result = run_sources(&mut index, &agents, vec![Box::new(reader)]).unwrap();
        assert_eq!(codes(&result), ["source_changed"]);
        assert_eq!(result.data.unwrap().failed, 0);
        assert_eq!(keys(&index), ["codex:renamed"]);
    }

    #[test]
    fn transcript_appended_during_parse_is_stored_stable() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        let path = ctx.roots.claude_projects.join("project/source.jsonl");
        write(&path, "original");
        let mut index = IndexSession::open(&ctx).unwrap();
        let (result, calls) = hooked(
            &mut index,
            sources::source_for(&ctx.discovery(), Agent::Claude).unwrap(),
            Box::new(move || {
                let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
                std::io::Write::write_all(&mut file, line("stable", "appended").as_bytes())
                    .unwrap();
            }),
        );
        assert_eq!(codes(&result), [] as [&str; 0]);
        assert_eq!(calls, 1);
        let key = stable_key(Agent::Claude);
        assert_eq!(texts(&index, &key), ["original"]);
        let status: String = index
            .connection
            .query_row("SELECT status FROM sources", [], |r| r.get(0))
            .unwrap();
        assert_eq!(status, "fresh");
        let next = index
            .refresh(&BTreeSet::from([Agent::Claude]), &RefreshOptions::QUERY)
            .unwrap();
        assert_eq!(next.data.unwrap().reparsed, 1);
        assert_eq!(texts(&index, &key), ["original", "appended"]);
    }

    #[test]
    fn transcript_replaced_during_parse_retries() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        let path = ctx.roots.claude_projects.join("project/source.jsonl");
        write(&path, "original");
        let mut index = IndexSession::open(&ctx).unwrap();
        let (result, calls) = hooked(
            &mut index,
            sources::source_for(&ctx.discovery(), Agent::Claude).unwrap(),
            Box::new(move || replace(&path, &line("stable", "original"))),
        );
        assert_eq!(codes(&result), ["source_changed"]);
        assert_eq!(calls, 2);
        assert_eq!(result.data.unwrap().failed, 0);
        assert_eq!(texts(&index, &stable_key(Agent::Claude)), ["original"]);
    }

    #[test]
    fn cursor_transcript_replaced_during_parse_retries_despite_its_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        let transcript = ctx
            .roots
            .cursor_projects
            .join("lossy-slug/agent-transcripts/stable/stable.jsonl");
        let contents = include_str!("../../tests/fixtures/jsonl/cursor.jsonl");
        fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        fs::write(&transcript, contents).unwrap();
        let meta = ctx.roots.cursor_chats.join("hash/stable/meta.json");
        fs::create_dir_all(meta.parent().unwrap()).unwrap();
        fs::write(&meta, r#"{"cwd":"/fixture","title":"Cursor title"}"#).unwrap();
        let store = rusqlite::Connection::open(meta.with_file_name("store.db")).unwrap();
        let value = crate::hex::hex(serde_json::json!({"name":"Store title"}).to_string());
        store
            .execute_batch(
                "PRAGMA journal_mode=WAL; CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT);",
            )
            .unwrap();
        store
            .execute("INSERT INTO meta VALUES('0', ?)", [value])
            .unwrap();
        let mut index = IndexSession::open(&ctx).unwrap();
        let reader = staged(&index, Agent::Cursor);
        let empty = DiscoveryCache::default();
        let discovery = reader
            .discover_with(&index.context.discovery(), Some(&empty))
            .unwrap();
        assert!(discovery.sessions[0].snapshot.is_some());
        drop(discovery);
        let (result, calls) = hooked(
            &mut index,
            reader,
            Box::new(move || replace(&transcript, contents)),
        );
        assert_eq!(codes(&result), ["source_changed"]);
        assert_eq!(calls, 2);
        assert_eq!(result.data.unwrap().failed, 0);
        assert_eq!(
            texts(&index, &stable_key(Agent::Cursor))
                .first()
                .map(String::as_str),
            Some("needle cursor café 🦀")
        );
    }

    #[test]
    fn devin_database_written_after_snapshot_ingests_the_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        let store = devin_store(&ctx);
        store
            .execute_batch(
                "INSERT INTO sessions VALUES('stable', '/fixture', 'Devin title', 1786356000, 1786356300, 1, 0);",
            )
            .unwrap();
        let node = |id: i64, parent: Option<i64>, text: &str| {
            let chat = serde_json::json!({"role":"user","content":text,"metadata":{"created_at":"2026-08-10T10:00:00Z","is_user_input":true,"telemetry":{"source":"user"}}});
            (id, parent, chat.to_string())
        };
        let insert = "INSERT INTO message_nodes(session_id, node_id, parent_node_id, chat_message, created_at, metadata) VALUES('stable',?1,?2,?3,1786356000,'{}')";
        store.execute(insert, node(1, None, "first")).unwrap();
        let mut index = IndexSession::open(&ctx).unwrap();
        let store = Mutex::new(store);
        let reader = EditedDiscovery {
            reader: staged(&index, Agent::Devin),
            edit: Box::new(move |discovery| {
                let store = store.lock().unwrap();
                store.execute(insert, node(2, Some(1), "second")).unwrap();
                store
                    .execute("UPDATE sessions SET main_chain_id=2", [])
                    .unwrap();
                discovery
            }),
        };
        let agents = BTreeSet::from([Agent::Devin]);
        let result = run_sources(&mut index, &agents, vec![Box::new(reader)]).unwrap();
        assert_eq!(codes(&result), [] as [&str; 0]);
        assert_eq!(result.data.unwrap().reparsed, 1);
        let key = stable_key(Agent::Devin);
        assert_eq!(texts(&index, &key), ["first"]);
        index.refresh(&agents, &RefreshOptions::QUERY).unwrap();
        assert_eq!(texts(&index, &key), ["first", "second"]);
    }

    struct StagingProbe {
        reader: Box<dyn Source>,
        staging: PathBuf,
        held: Arc<Mutex<Vec<usize>>>,
    }

    impl Source for StagingProbe {
        fn agent(&self) -> Agent {
            self.reader.agent()
        }
        fn discover_with(
            &self,
            ctx: &slugline::DiscoveryContext,
            previous: Option<&dyn slugline::sources::DiscoveryLookup>,
        ) -> slugline::Result<Discovery> {
            self.reader.discover_with(ctx, previous)
        }
        fn parse(
            &self,
            raw: &RawSession,
            options: &slugline::sources::ParseOptions,
            observer: Option<&mut dyn slugline::sources::ParseObserver>,
            emit: &mut dyn FnMut(Entry) -> slugline::Result<()>,
        ) -> slugline::Result<ParsedSession> {
            let snapshots = fs::read_dir(&self.staging)
                .unwrap()
                .filter(|entry| {
                    entry
                        .as_ref()
                        .unwrap()
                        .file_name()
                        .to_string_lossy()
                        .starts_with("slugline-snapshot-")
                })
                .count();
            self.held.lock().unwrap().push(snapshots);
            self.reader.parse(raw, options, observer, emit)
        }
        fn transcript<'a>(&self, raw: &'a RawSession) -> Option<&'a Path> {
            self.reader.transcript(raw)
        }
    }

    #[test]
    fn later_agents_release_their_snapshots_until_their_own_ingest() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        write(
            &ctx.roots.claude_projects.join("project/source.jsonl"),
            "claude text",
        );
        let store = devin_store(&ctx);
        store
            .execute_batch(
                "INSERT INTO sessions VALUES('stable','/fixture','Devin title',1,2,NULL,0);",
            )
            .unwrap();
        let mut index = IndexSession::open(&ctx).unwrap();
        let held = Arc::new(Mutex::new(Vec::new()));
        let probe = |agent| -> Box<dyn Source> {
            Box::new(StagingProbe {
                reader: staged(&index, agent),
                staging: index.staging.path.clone(),
                held: Arc::clone(&held),
            })
        };
        let readers = vec![probe(Agent::Claude), probe(Agent::Devin)];
        let agents = BTreeSet::from([Agent::Claude, Agent::Devin]);
        let result = run_sources(&mut index, &agents, readers).unwrap();
        assert_eq!(codes(&result), [] as [&str; 0]);
        assert_eq!(result.data.unwrap().reparsed, 2);
        assert_eq!(*held.lock().unwrap(), [0, 1]);
        assert_eq!(keys(&index), ["claude:stable", "devin:stable"]);
    }

    #[test]
    fn agents_above_the_limit_release_their_snapshots() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        write(
            &ctx.roots.claude_projects.join("project/source.jsonl"),
            "claude text",
        );
        let store = devin_store(&ctx);
        store
            .execute_batch(
                "INSERT INTO sessions VALUES('stable','/fixture','Devin title',1,2,NULL,0);
                 INSERT INTO sessions VALUES('other','/fixture','Devin title',1,2,NULL,0);",
            )
            .unwrap();
        let mut index = IndexSession::open(&ctx).unwrap();
        let held = Arc::new(Mutex::new(Vec::new()));
        let probe = |agent| -> Box<dyn Source> {
            Box::new(StagingProbe {
                reader: staged(&index, agent),
                staging: index.staging.path.clone(),
                held: Arc::clone(&held),
            })
        };
        let readers = vec![probe(Agent::Claude), probe(Agent::Devin)];
        let agents = BTreeSet::from([Agent::Claude, Agent::Devin]);
        let options = RefreshOptions {
            build: BuildPolicy::Limit {
                max_ms: 4,
                admission: crate::Admission::PerAgent,
            },
            ..RefreshOptions::QUERY
        };
        let result = index
            .refresh_from(&agents, &options, readers, scrub::Drops::Clear)
            .unwrap()
            .status;
        assert_eq!(codes(&result), ["index_required"]);
        assert_eq!(keys(&index), ["claude:stable"]);
        assert_eq!(*held.lock().unwrap(), [0]);
    }

    fn two_sessions(ctx: &Context) -> IndexSession {
        for id in ["one", "two"] {
            write_session(
                &ctx.roots
                    .claude_projects
                    .join(format!("project/{id}.jsonl")),
                id,
                &format!("{id} text"),
            );
        }
        let mut index = IndexSession::open(ctx).unwrap();
        let result = index
            .refresh(&BTreeSet::from([Agent::Claude]), &RefreshOptions::QUERY)
            .unwrap();
        assert_eq!(codes(&result), [] as [&str; 0]);
        index
    }

    fn run_row(index: &IndexSession) -> (i64, String) {
        index
            .connection
            .query_row(
                "SELECT generation,status FROM refresh_runs WHERE agent='claude'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
    }

    #[test]
    fn failed_discovery_keeps_the_previous_sessions_visible() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        let mut index = two_sessions(&ctx);
        let visible = keys(&index);
        let (generation, _) = run_row(&index);
        let reader = EditedDiscovery {
            reader: sources::source_for(&ctx.discovery(), Agent::Claude).unwrap(),
            edit: Box::new(|_| {
                Err(slugline::Error::InvalidArgument(
                    "synthetic discovery failure".into(),
                ))
            }),
        };
        let agents = BTreeSet::from([Agent::Claude]);
        let result = run_sources(&mut index, &agents, vec![Box::new(reader)]).unwrap();
        assert!(result.incomplete);
        assert_eq!(codes(&result), ["source_unavailable"]);
        assert_eq!(keys(&index), visible);
        assert_eq!(visible, ["claude:one", "claude:two"]);
        assert_eq!(run_row(&index), (generation, "incomplete".into()));
    }

    #[test]
    fn failed_antigravity_discovery_with_a_list_withholds_the_previous_generation() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path()).with_exclusions(
            crate::Exclusions::parse(br#"{"version":1,"sessions":["antigravity:top"],"paths":[]}"#)
                .unwrap(),
        );
        let folder = ctx.roots.antigravity_data.join("conversations");
        fs::create_dir_all(&folder).unwrap();
        let db = Connection::open(folder.join("child.db")).unwrap();
        db.execute_batch(include_str!(
            "../../tests/fixtures/antigravity-steps-schema.sql"
        ))
        .unwrap();
        db.execute_batch(include_str!(
            "../../tests/fixtures/cli-goldens/antigravity-native.sql"
        ))
        .unwrap();
        let mut index = IndexSession::open(&ctx).unwrap();
        let agents = BTreeSet::from([Agent::Antigravity]);
        index.refresh(&agents, &RefreshOptions::QUERY).unwrap();
        assert_eq!(keys(&index), ["antigravity:child"]);
        let reader = EditedDiscovery {
            reader: staged(&index, Agent::Antigravity),
            edit: Box::new(|_| {
                Err(slugline::Error::InvalidArgument(
                    "synthetic discovery failure".into(),
                ))
            }),
        };
        let result = run_sources(&mut index, &agents, vec![Box::new(reader)]).unwrap();
        assert!(result.incomplete);
        assert_eq!(codes(&result), ["source_unavailable"]);
        assert_eq!(keys(&index), Vec::<String>::new());
        index.refresh(&agents, &RefreshOptions::QUERY).unwrap();
        assert_eq!(keys(&index), ["antigravity:child"]);
    }

    #[test]
    fn query_opened_during_discovery_refreshes_instead_of_coalescing() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        let project = ctx.roots.claude_projects.join("project");
        write_session(&project.join("one.jsonl"), "one", "one text");
        let mut index = IndexSession::open(&ctx).unwrap();
        let opened = Arc::new(Mutex::new(None));
        let (slot, hook_ctx) = (Arc::clone(&opened), ctx.clone());
        let reader = EditedDiscovery {
            reader: sources::source_for(&ctx.discovery(), Agent::Claude).unwrap(),
            edit: Box::new(move |discovery| {
                write_session(&project.join("late.jsonl"), "late", "late text");
                *slot.lock().unwrap() = Some(IndexSession::open(&hook_ctx).unwrap());
                discovery
            }),
        };
        let agents = BTreeSet::from([Agent::Claude]);
        let result = run_sources(&mut index, &agents, vec![Box::new(reader)]).unwrap();
        assert_eq!(codes(&result), [] as [&str; 0]);
        assert_eq!(keys(&index), ["claude:one"]);
        let mut late = opened.lock().unwrap().take().unwrap();
        let status = late.refresh(&agents, &RefreshOptions::QUERY).unwrap();
        assert!(!status.incomplete, "{:?}", status.diagnostics);
        assert!(status.data.unwrap().discovered > 0);
        assert_eq!(keys(&late), ["claude:late", "claude:one"]);
    }

    #[test]
    fn unverified_refresh_during_a_pending_rebuild_writes_nothing_and_is_incomplete() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        let mut index = two_sessions(&ctx);
        let (generation, _) = run_row(&index);
        let db = rusqlite::Connection::open(ctx.index_dir.join(crate::index::DATABASE)).unwrap();
        db.execute("UPDATE settings SET coverage_pending='full'", [])
            .unwrap();
        drop(db);
        let agents = BTreeSet::from([Agent::Claude]);
        let result = index.refresh(&agents, &RefreshOptions::QUERY).unwrap();
        assert!(result.incomplete);
        assert_eq!(codes(&result), ["coverage_rebuild_pending"]);
        assert_eq!(run_row(&index).0, generation);
    }

    #[test]
    fn rejected_checkpoints_share_only_a_complete_retry_inventory() {
        for incomplete in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let ctx = context(dir.path());
            let mut index = two_sessions(&ctx);
            let project = ctx.roots.claude_projects.join("project");
            for id in ["one", "two"] {
                write_session(&project.join(format!("{id}.jsonl")), id, "replacement");
            }
            let inventories = Arc::new(AtomicUsize::new(0));
            let calls = Arc::clone(&inventories);
            let reader = EditedDiscovery {
                reader: sources::source_for(&ctx.discovery(), Agent::Claude).unwrap(),
                edit: Box::new(move |discovery| {
                    let retry = calls.fetch_add(1, Relaxed) == 1;
                    discovery.map(|mut found| {
                        if retry && incomplete {
                            found.complete_agents.clear();
                        }
                        found
                    })
                }),
            };
            let agents = BTreeSet::from([Agent::Claude]);
            let result = run_sources(&mut index, &agents, vec![Box::new(reader)]).unwrap();
            assert_eq!(result.incomplete, incomplete);
            assert_eq!(result.data.unwrap().reparsed, 2);
            assert_eq!(inventories.load(Relaxed), if incomplete { 3 } else { 2 });
            for id in ["one", "two"] {
                assert_eq!(
                    texts(&index, &format!("claude:{id}").parse().unwrap()),
                    ["replacement"]
                );
            }
        }
    }

    #[test]
    fn incomplete_retry_keeps_unseen_rows_after_a_rejected_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        let mut index = two_sessions(&ctx);
        let project = ctx.roots.claude_projects.join("project");
        write_session(&project.join("one.jsonl"), "one", "replacement text");
        fs::remove_file(project.join("two.jsonl")).unwrap();
        let archive = ctx.roots.archive.clone().unwrap();
        let reader = EditedDiscovery {
            reader: sources::source_for(&ctx.discovery(), Agent::Claude).unwrap(),
            edit: Box::new(move |discovery| {
                fs::create_dir_all(archive.parent().unwrap()).unwrap();
                fs::write(&archive, "unreadable as an archive").unwrap();
                discovery
            }),
        };
        let agents = BTreeSet::from([Agent::Claude]);
        let result = run_sources(&mut index, &agents, vec![Box::new(reader)]).unwrap();
        assert!(result.incomplete);
        assert_eq!(codes(&result), ["source_unavailable"]);
        assert_eq!(run_row(&index), (2, "incomplete".into()));
        let stats = result.data.unwrap();
        assert_eq!((stats.reparsed, stats.removed), (1, 0));
        assert_eq!(
            texts(&index, &"claude:one".parse().unwrap()),
            ["replacement text"]
        );
        assert_eq!(texts(&index, &"claude:two".parse().unwrap()), ["two text"]);
    }

    #[test]
    fn partial_discovery_keeps_an_omitted_session_visible() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        let mut index = two_sessions(&ctx);
        let (generation, _) = run_row(&index);
        let reader = EditedDiscovery {
            reader: sources::source_for(&ctx.discovery(), Agent::Claude).unwrap(),
            edit: Box::new(|discovery| {
                discovery.map(|mut d| {
                    d.sessions.retain(|s| s.key.id != "two");
                    d.complete_agents.clear();
                    d
                })
            }),
        };
        let agents = BTreeSet::from([Agent::Claude]);
        let result = run_sources(&mut index, &agents, vec![Box::new(reader)]).unwrap();
        assert!(result.incomplete);
        assert_eq!(codes(&result), ["incomplete_inventory"]);
        assert_eq!(run_row(&index), (generation + 1, "incomplete".into()));
        assert_eq!(keys(&index), ["claude:one", "claude:two"]);
        let two = SessionKey {
            agent: Agent::Claude,
            id: "two".into(),
        };
        assert_eq!(texts(&index, &two), ["two text"]);
    }

    #[test]
    fn failed_first_discovery_records_generation_zero_then_recovers() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        write_session(
            &ctx.roots.claude_projects.join("project/one.jsonl"),
            "one",
            "one text",
        );
        let mut index = IndexSession::open(&ctx).unwrap();
        let reader = EditedDiscovery {
            reader: sources::source_for(&ctx.discovery(), Agent::Claude).unwrap(),
            edit: Box::new(|_| {
                Err(slugline::Error::InvalidArgument(
                    "synthetic discovery failure".into(),
                ))
            }),
        };
        let agents = BTreeSet::from([Agent::Claude]);
        let result = run_sources(&mut index, &agents, vec![Box::new(reader)]).unwrap();
        assert_eq!(codes(&result), ["source_unavailable"]);
        assert_eq!(run_row(&index), (0, "incomplete".into()));
        assert_eq!(keys(&index), [] as [&str; 0]);
        let result = index.refresh(&agents, &RefreshOptions::QUERY).unwrap();
        assert_eq!(codes(&result), [] as [&str; 0]);
        assert_eq!(run_row(&index), (1, "complete".into()));
        assert_eq!(keys(&index), ["claude:one"]);
        index.verify_integrity().unwrap();
    }

    #[test]
    fn incomplete_run_carries_forward_only_unlisted_sources() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        write_session(
            &ctx.roots.claude_projects.join("project/three.jsonl"),
            "three",
            "three text",
        );
        let mut index = two_sessions(&ctx);
        assert_eq!(keys(&index), ["claude:one", "claude:three", "claude:two"]);
        let reader = EditedDiscovery {
            reader: sources::source_for(&ctx.discovery(), Agent::Claude).unwrap(),
            edit: Box::new(|discovery| {
                discovery.map(|mut d| {
                    d.sessions.retain(|s| s.key.id != "three");
                    d.sessions.sort_by(|a, b| a.source.cmp(&b.source));
                    for s in &mut d.sessions {
                        if s.key.id == "two" {
                            s.key.id = "one".into();
                        }
                    }
                    d
                })
            }),
        };
        let agents = BTreeSet::from([Agent::Claude]);
        let result = run_sources(&mut index, &agents, vec![Box::new(reader)]).unwrap();
        assert_eq!(codes(&result), ["duplicate_identity"]);
        assert_eq!(keys(&index), ["claude:one", "claude:three"]);
    }

    struct StallingSource {
        reader: Box<dyn Source>,
        calls: AtomicUsize,
    }

    impl Source for StallingSource {
        fn agent(&self) -> Agent {
            self.reader.agent()
        }
        fn discover_with(
            &self,
            ctx: &slugline::DiscoveryContext,
            previous: Option<&dyn slugline::sources::DiscoveryLookup>,
        ) -> slugline::Result<Discovery> {
            self.reader.discover_with(ctx, previous)
        }
        fn parse(
            &self,
            raw: &RawSession,
            options: &slugline::sources::ParseOptions,
            observer: Option<&mut dyn slugline::sources::ParseObserver>,
            emit: &mut dyn FnMut(Entry) -> slugline::Result<()>,
        ) -> slugline::Result<ParsedSession> {
            let parsed = self.reader.parse(raw, options, observer, emit)?;
            self.calls.fetch_add(1, Relaxed);
            if self.calls.load(Relaxed) == 2 {
                println!("STALLED {}", raw.key.id);
                std::io::Write::flush(&mut std::io::stdout()).unwrap();
                std::io::stdin().read_line(&mut String::new()).unwrap();
            }
            Ok(parsed)
        }
        fn transcript<'a>(&self, raw: &'a RawSession) -> Option<&'a Path> {
            self.reader.transcript(raw)
        }
        fn drifted(&self, raw: &RawSession) -> bool {
            self.reader.drifted(raw)
        }
    }

    struct Killed(std::process::Child);

    impl Drop for Killed {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    #[ignore = "Subprocess worker invoked explicitly by killed_run_keeps_replaced_sources_visible"]
    fn killed_run_worker() {
        let Ok(base) = std::env::var("SLIMETRAIL_KILLED_RUN_BASE") else {
            return;
        };
        let ctx = context(Path::new(&base));
        let mut index = IndexSession::open(&ctx).unwrap();
        let reader = StallingSource {
            reader: sources::source_for(&ctx.discovery(), Agent::Claude).unwrap(),
            calls: AtomicUsize::new(0),
        };
        run_sources(
            &mut index,
            &BTreeSet::from([Agent::Claude]),
            vec![Box::new(reader)],
        )
        .unwrap();
    }

    #[test]
    fn killed_run_keeps_replaced_sources_visible() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        let agents = BTreeSet::from([Agent::Claude]);
        drop(two_sessions(&ctx));
        for id in ["one", "two"] {
            let path = ctx
                .roots
                .claude_projects
                .join(format!("project/{id}.jsonl"));
            write_session(&path, id, &format!("{id} replaced"));
        }
        let mut child = Killed(
            std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "index::refresh::tests::killed_run_worker",
                    "--ignored",
                    "--nocapture",
                ])
                .env("SLIMETRAIL_KILLED_RUN_BASE", dir.path())
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let mut output = std::io::BufReader::new(child.0.stdout.take().unwrap());
        let stalled = loop {
            let mut line = String::new();
            assert_ne!(
                std::io::BufRead::read_line(&mut output, &mut line).unwrap(),
                0,
                "worker exited before stalling"
            );
            if let Some(id) = line.trim().strip_prefix("STALLED ") {
                break id.to_owned();
            }
        };
        let replaced = if stalled == "one" { "two" } else { "one" };
        let session = |id: &str| SessionKey {
            agent: Agent::Claude,
            id: id.into(),
        };
        let mut stale = IndexSession::open(&ctx).unwrap();
        let result = stale
            .refresh(
                &agents,
                &RefreshOptions {
                    wait: std::time::Duration::from_millis(50),
                    ..RefreshOptions::QUERY
                },
            )
            .unwrap();
        assert_eq!(codes(&result), ["refresh_in_progress"]);
        assert_eq!(keys(&stale), ["claude:one", "claude:two"]);
        assert_eq!(
            texts(&stale, &session(replaced)),
            [format!("{replaced} replaced")]
        );
        assert_eq!(
            texts(&stale, &session(&stalled)),
            [format!("{stalled} text")]
        );
        drop(stale);
        drop(child);
        let mut next = IndexSession::open(&ctx).unwrap();
        let result = next.refresh(&agents, &RefreshOptions::QUERY).unwrap();
        assert_eq!(codes(&result), [] as [&str; 0]);
        let stats = result.data.unwrap();
        assert_eq!((stats.reused, stats.reparsed), (1, 1));
        for id in ["one", "two"] {
            assert_eq!(texts(&next, &session(id)), [format!("{id} replaced")]);
        }
        next.verify_integrity().unwrap();
    }

    fn planned_raw(id: &str, dependencies: &[&str], signature: &str) -> RawSession {
        RawSession {
            key: stable_key(Agent::Claude),
            source: id.into(),
            dependencies: dependencies.iter().map(PathBuf::from).collect(),
            fingerprint: crate::Fingerprint {
                signature: signature.into(),
                title_mark: None,
            },
            snapshot: None,
        }
    }

    fn append(consumed: u64) -> AppendState {
        AppendState {
            consumed,
            chunks: Vec::new(),
            spot_checked: false,
            lines: 0,
            entries: 0,
            malformed: 0,
            dev: 0,
            ino: 0,
            others: String::new(),
            session: crate::Session {
                key: stable_key(Agent::Claude),
                title: None,
                title_origin: None,
                source_updated_at: None,
                cwd: None,
                branch: None,
                started_at: None,
                updated_at: None,
                parent: None,
                source: "t".into(),
                archived: false,
            },
        }
    }

    fn cached(raw: &RawSession, state: Option<SourceState>) -> (String, CachedSource) {
        (
            raw.source.clone(),
            CachedSource {
                key: raw.key.clone(),
                dependencies: raw.dependencies.clone(),
                fingerprint: raw.fingerprint.clone(),
                state,
            },
        )
    }

    #[test]
    fn only_unchanged_unsnapshotted_sources_are_reused() {
        let raw = planned_raw("t", &["t"], "same");
        let previous = DiscoveryCache {
            by_source: BTreeMap::from([cached(&raw, None)]),
            verify: false,
        };
        assert!(reusable(&raw, &previous));
        assert!(!reusable(&planned_raw("t", &["t"], "changed"), &previous));
        assert!(!reusable(
            &planned_raw("t", &["t", "settings"], "same"),
            &previous
        ));
        let snapshot = crate::PrivateSnapshot {
            directory: tempfile::tempdir().unwrap(),
            database: PathBuf::from("db"),
        };
        let snapshotted = RawSession {
            snapshot: Some(std::sync::Arc::new(snapshot)),
            ..planned_raw("t", &["t"], "same")
        };
        assert!(!reusable(&snapshotted, &previous));
    }

    #[test]
    fn resume_uses_a_fresh_then_partial_append_state_with_the_same_key_and_dependencies() {
        let raw = planned_raw("t", &["t"], "grown");
        let fresh = DiscoveryCache {
            by_source: BTreeMap::from([cached(&raw, Some(SourceState::Append(append(10))))]),
            verify: false,
        };
        let partial = BTreeMap::from([cached(&raw, Some(SourceState::Append(append(20))))]);
        assert_eq!(resume_state(&raw, &fresh, &partial), Some(append(10)));
        assert_eq!(
            resume_state(&raw, &DiscoveryCache::default(), &partial),
            Some(append(20))
        );
        let moved = planned_raw("t", &["t", "settings"], "grown");
        assert_eq!(resume_state(&moved, &fresh, &BTreeMap::new()), None);
        let content = DiscoveryCache {
            by_source: BTreeMap::from([cached(
                &raw,
                Some(SourceState::Content {
                    sha256: String::new(),
                }),
            )]),
            verify: false,
        };
        assert_eq!(resume_state(&raw, &content, &partial), None);
    }

    struct ResumeRecorder {
        reader: Box<dyn Source>,
        resumed: Arc<Mutex<Vec<bool>>>,
    }

    impl Source for ResumeRecorder {
        fn agent(&self) -> Agent {
            self.reader.agent()
        }
        fn discover_with(
            &self,
            ctx: &slugline::DiscoveryContext,
            previous: Option<&dyn slugline::sources::DiscoveryLookup>,
        ) -> slugline::Result<Discovery> {
            self.reader.discover_with(ctx, previous)
        }
        fn parse(
            &self,
            raw: &RawSession,
            options: &slugline::sources::ParseOptions,
            observer: Option<&mut dyn slugline::sources::ParseObserver>,
            emit: &mut dyn FnMut(Entry) -> slugline::Result<()>,
        ) -> slugline::Result<ParsedSession> {
            self.resumed.lock().unwrap().push(options.start_offset != 0);
            self.reader.parse(raw, options, observer, emit)
        }
        fn transcript<'a>(&self, raw: &'a RawSession) -> Option<&'a Path> {
            self.reader.transcript(raw)
        }
        fn drifted(&self, raw: &RawSession) -> bool {
            self.reader.drifted(raw)
        }
    }

    fn append_line(path: &Path, text: &str) {
        let mut file = fs::OpenOptions::new().append(true).open(path).unwrap();
        std::io::Write::write_all(&mut file, line("stable", text).as_bytes()).unwrap();
    }

    #[test]
    fn undecodable_append_state_falls_back_to_a_full_reparse() {
        for stored in ["state", "json_extract(state,'$.state')", "'not json'"] {
            let dir = tempfile::tempdir().unwrap();
            let ctx = context(dir.path());
            let path = ctx.roots.claude_projects.join("project/source.jsonl");
            write(&path, "original");
            let agents = BTreeSet::from([Agent::Claude]);
            let mut index = IndexSession::open(&ctx).unwrap();
            index.refresh(&agents, &RefreshOptions::QUERY).unwrap();
            rusqlite::Connection::open(ctx.index_dir.join(crate::index::DATABASE))
                .unwrap()
                .execute(&format!("UPDATE sources SET state={stored}"), [])
                .unwrap();
            append_line(&path, "appended");
            let resumed = Arc::new(Mutex::new(Vec::new()));
            let recorder = |resumed: &Arc<Mutex<Vec<bool>>>| {
                Box::new(ResumeRecorder {
                    reader: sources::source_for(&ctx.discovery(), Agent::Claude).unwrap(),
                    resumed: Arc::clone(resumed),
                })
            };
            let result = run_sources(&mut index, &agents, vec![recorder(&resumed)]).unwrap();
            assert_eq!(codes(&result), [] as [&str; 0]);
            assert_eq!(result.data.unwrap().reparsed, 1);
            assert_eq!(
                std::mem::take(&mut *resumed.lock().unwrap()),
                [stored == "state"],
                "{stored}"
            );
            let key = stable_key(Agent::Claude);
            assert_eq!(texts(&index, &key), ["original", "appended"]);
            append_line(&path, "third");
            run_sources(&mut index, &agents, vec![recorder(&resumed)]).unwrap();
            assert_eq!(std::mem::take(&mut *resumed.lock().unwrap()), [true]);
            assert_eq!(texts(&index, &key), ["original", "appended", "third"]);
        }
    }

    struct SharedTargets<S> {
        inner: S,
        targets: Arc<Mutex<Vec<Option<SessionKey>>>>,
        fail_targeted: bool,
    }

    impl<S: Source> Source for SharedTargets<S> {
        fn agent(&self) -> Agent {
            self.inner.agent()
        }
        fn discover_with(
            &self,
            ctx: &slugline::DiscoveryContext,
            previous: Option<&dyn slugline::sources::DiscoveryLookup>,
        ) -> slugline::Result<Discovery> {
            self.inner.discover_with(ctx, previous)
        }
        fn inventory(
            &self,
            ctx: &slugline::DiscoveryContext,
            lookup: Option<&dyn slugline::sources::DiscoveryLookup>,
            key: Option<&SessionKey>,
        ) -> slugline::Result<slugline::Inventory> {
            self.targets.lock().unwrap().push(key.cloned());
            if self.fail_targeted && key.is_some() {
                return Err(slugline::Error::InvalidArgument(
                    "synthetic targeted inventory failure".into(),
                ));
            }
            self.inner.inventory(ctx, lookup, key)
        }
        fn parse(
            &self,
            raw: &RawSession,
            options: &slugline::sources::ParseOptions,
            observer: Option<&mut dyn slugline::sources::ParseObserver>,
            emit: &mut dyn FnMut(Entry) -> slugline::Result<()>,
        ) -> slugline::Result<ParsedSession> {
            self.inner.parse(raw, options, observer, emit)
        }
        fn transcript<'a>(&self, raw: &'a RawSession) -> Option<&'a Path> {
            self.inner.transcript(raw)
        }
        fn drifted(&self, raw: &RawSession) -> bool {
            self.inner.drifted(raw)
        }
    }

    struct RecordingParseSource {
        reader: Box<dyn Source>,
        action: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    }

    impl Source for RecordingParseSource {
        fn agent(&self) -> Agent {
            self.reader.agent()
        }
        fn discover_with(
            &self,
            ctx: &slugline::DiscoveryContext,
            previous: Option<&dyn slugline::sources::DiscoveryLookup>,
        ) -> slugline::Result<Discovery> {
            self.reader.discover_with(ctx, previous)
        }
        fn inventory(
            &self,
            ctx: &slugline::DiscoveryContext,
            lookup: Option<&dyn slugline::sources::DiscoveryLookup>,
            key: Option<&SessionKey>,
        ) -> slugline::Result<slugline::Inventory> {
            self.reader.inventory(ctx, lookup, key)
        }
        fn parse(
            &self,
            raw: &RawSession,
            options: &slugline::sources::ParseOptions,
            observer: Option<&mut dyn slugline::sources::ParseObserver>,
            emit: &mut dyn FnMut(Entry) -> slugline::Result<()>,
        ) -> slugline::Result<ParsedSession> {
            let action = self.action.lock().unwrap().take();
            if let Some(action) = action {
                action();
                return Err(slugline::Error::InvalidArgument(
                    "synthetic drift failure".into(),
                ));
            }
            self.reader.parse(raw, options, observer, emit)
        }
        fn transcript<'a>(&self, raw: &'a RawSession) -> Option<&'a Path> {
            self.reader.transcript(raw)
        }
        fn drifted(&self, raw: &RawSession) -> bool {
            self.reader.drifted(raw)
        }
    }

    #[test]
    fn drifted_antigravity_session_in_refresh_rediscovers_only_its_key() {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, summaries) = crate::testing::antigravity_store(dir.path());
        let key: SessionKey = "antigravity:child".parse().unwrap();
        let mut index = IndexSession::open(&ctx).unwrap();
        let targets = Arc::new(Mutex::new(Vec::new()));
        let hook = SharedTargets {
            inner: super::super::exact::tests::AntigravityRetryHook {
                reader: sources::source_for(&ctx.discovery(), Agent::Antigravity).unwrap(),
                summaries,
                enum_faults_left: Mutex::new(0),
                faults_left: Mutex::new(1),
                link_parent: None,
                targets: Mutex::new(Vec::new()),
            },
            targets: Arc::clone(&targets),
            fail_targeted: false,
        };
        let agents = BTreeSet::from([Agent::Antigravity]);
        let result = run_sources(&mut index, &agents, vec![Box::new(hook)]).unwrap();

        assert_eq!(*targets.lock().unwrap(), [None, Some(key.clone())]);
        assert_eq!(result.data.unwrap().failed, 0);
        assert_eq!(texts(&index, &key), ["native prompt"]);
    }

    #[test]
    fn refresh_targeted_rediscovery_failure_marks_incomplete_and_drops_stored() {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, summaries) = crate::testing::antigravity_store(dir.path());
        let key: SessionKey = "antigravity:child".parse().unwrap();
        let mut index = crate::testing::index_with_older_reader(&ctx);
        let targets = Arc::new(Mutex::new(Vec::new()));
        let hook = SharedTargets {
            inner: super::super::exact::tests::AntigravityRetryHook {
                reader: sources::source_for(&ctx.discovery(), Agent::Antigravity).unwrap(),
                summaries,
                enum_faults_left: Mutex::new(0),
                faults_left: Mutex::new(1),
                link_parent: None,
                targets: Mutex::new(Vec::new()),
            },
            targets: Arc::clone(&targets),
            fail_targeted: true,
        };
        let agents = BTreeSet::from([Agent::Antigravity]);
        let result = run_sources(&mut index, &agents, vec![Box::new(hook)]).unwrap();

        assert_eq!(*targets.lock().unwrap(), [None, Some(key.clone())]);
        assert!(result.incomplete);
        assert_eq!(result.data.unwrap().failed, 1);
        assert!(index.session(&key).unwrap().is_none());
        assert!(!tells_of_kept_result(&result.diagnostics));
        let status: String = index
            .connection
            .query_row(
                "SELECT status FROM refresh_runs WHERE agent='antigravity'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(status, "incomplete");
    }

    #[test]
    fn refresh_targeted_rediscovery_records_exclusion_matches_and_omits_session() {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, summaries) = crate::testing::antigravity_store(dir.path());
        let top: SessionKey = "antigravity:top".parse().unwrap();
        let key: SessionKey = "antigravity:child".parse().unwrap();
        let mut index = IndexSession::open(&ctx).unwrap();
        let _ = index.matcher().unwrap();
        assert!(index.match_cache.borrow().is_some());

        let hook = super::super::exact::tests::AntigravityRetryHook {
            reader: sources::source_for(&ctx.discovery(), Agent::Antigravity).unwrap(),
            summaries,
            enum_faults_left: Mutex::new(0),
            faults_left: Mutex::new(1),
            link_parent: Some("top"),
            targets: Mutex::new(Vec::new()),
        };
        let raw = hook
            .inventory(&ctx.discovery(), None, Some(&key))
            .unwrap()
            .discovery
            .sessions
            .pop()
            .unwrap();
        hook.targets.lock().unwrap().clear();

        let mut writer = index
            .writer(RefreshOptions::FULL.wait, None)
            .unwrap()
            .unwrap();
        let generation = store::next_generation(
            &writer.connection,
            index.namespace_for(Agent::Antigravity),
            Agent::Antigravity,
        )
        .unwrap();
        let mut run = AgentRun {
            diagnostics: Vec::new(),
            enumeration_complete: true,
            drifted_parse: false,
            matched: crate::Exclusions::default(),
            reused_matched: store::ReusedMatches::default(),
            retries: BTreeMap::new(),
            seen: BTreeSet::new(),
            reused: BTreeSet::new(),
            ingested: Ingested::default(),
            stats: IndexStats::default(),
        };
        let mut matcher = None;
        let settled = settle(
            &index,
            &mut writer,
            &hook,
            (raw, None, None),
            generation,
            &mut run,
            &mut matcher,
        )
        .unwrap();

        assert_eq!(*hook.targets.lock().unwrap(), [Some(key)]);
        assert!(index.match_cache.borrow().is_none());
        assert!(index.left_out());
        assert!(run.matched.entries().contains(&top.to_string()));
        assert!(run.enumeration_complete);
        assert!(matches!(settled.attempt.outcome, Outcome::Failed));
        assert!(settled.kept.is_none());
    }

    #[test]
    fn refresh_targeted_rediscovery_keeps_stored_when_version_matches() {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, summaries) = crate::testing::antigravity_store(dir.path());
        let key: SessionKey = "antigravity:child".parse().unwrap();
        let mut index = crate::testing::index_with_older_reader(&ctx);
        let targets = Arc::new(Mutex::new(Vec::new()));
        let hook = SharedTargets {
            inner: super::super::exact::tests::AntigravityRetryHook {
                reader: sources::source_for(&ctx.discovery(), Agent::Antigravity).unwrap(),
                summaries,
                enum_faults_left: Mutex::new(0),
                faults_left: Mutex::new(2),
                link_parent: None,
                targets: Mutex::new(Vec::new()),
            },
            targets: Arc::clone(&targets),
            fail_targeted: false,
        };
        let agents = BTreeSet::from([Agent::Antigravity]);
        let result = run_sources(&mut index, &agents, vec![Box::new(hook)]).unwrap();

        assert_eq!(*targets.lock().unwrap(), [None, Some(key.clone())]);
        assert!(result.incomplete);
        assert!(tells_of_kept_result(&result.diagnostics));
        assert!(index.session(&key).unwrap().is_some());
    }

    #[test]
    fn refresh_targeted_rediscovery_drops_session_deleted_before_retry() {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, summaries) = crate::testing::antigravity_store(dir.path());
        let key: SessionKey = "antigravity:child".parse().unwrap();
        let mut index = crate::testing::index_with_older_reader(&ctx);
        let db = ctx.roots.antigravity_data.join("conversations/child.db");
        let targets = Arc::new(Mutex::new(Vec::new()));
        let hook = SharedTargets {
            inner: RecordingParseSource {
                reader: sources::source_for(&ctx.discovery(), Agent::Antigravity).unwrap(),
                action: Mutex::new(Some(Box::new(move || {
                    rusqlite::Connection::open(&summaries)
                        .unwrap()
                        .execute("DELETE FROM conversation_summaries", [])
                        .unwrap();
                    fs::remove_file(&db).unwrap();
                }))),
            },
            targets: Arc::clone(&targets),
            fail_targeted: false,
        };
        let agents = BTreeSet::from([Agent::Antigravity]);
        let result = run_sources(&mut index, &agents, vec![Box::new(hook)]).unwrap();

        assert_eq!(*targets.lock().unwrap(), [None, Some(key.clone())]);
        assert!(index.session(&key).unwrap().is_none());
        assert!(!tells_of_kept_result(&result.diagnostics));
    }

    #[test]
    fn refresh_jsonl_source_rewritten_to_new_key_uses_full_rediscovery() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        let path = ctx.roots.codex_sessions.join("rollout-stable.jsonl");
        fs::create_dir_all(&ctx.roots.codex_sessions).unwrap();
        fs::write(&path, rollout("original text")).unwrap();
        let mut index = IndexSession::open(&ctx).unwrap();
        let targets = Arc::new(Mutex::new(Vec::new()));
        let hook = SharedTargets {
            inner: RecordingParseSource {
                reader: sources::source_for(&ctx.discovery(), Agent::Codex).unwrap(),
                action: Mutex::new(Some(Box::new(move || {
                    fs::write(
                        &path,
                        "{\"type\":\"session_meta\",\"payload\":{\"id\":\"renamed\"}}\n",
                    )
                    .unwrap();
                }))),
            },
            targets: Arc::clone(&targets),
            fail_targeted: false,
        };
        let agents = BTreeSet::from([Agent::Codex]);
        let result = run_sources(&mut index, &agents, vec![Box::new(hook)]).unwrap();

        assert_eq!(*targets.lock().unwrap(), [None, None]);
        assert_eq!(codes(&result), ["source_changed"]);
        assert_eq!(result.data.unwrap().failed, 0);
        assert_eq!(keys(&index), ["codex:renamed"]);
    }

    mod codex_titles {
        use crate::{
            Agent, Context, DiscoveryCache, SessionKey, TitleOrigin,
            sources::{
                jsonl::{FAILING_TITLE_READS, UNAVAILABLE_TITLE_MARK, fail_title_reads},
                source_for,
            },
            testing::context,
        };
        use std::{
            collections::BTreeSet,
            fs::{self, File},
            path::PathBuf,
            time::{Duration, SystemTime},
        };

        #[test]
        fn title_read_failures_keep_each_sessions_cached_title() {
            let dir = tempfile::tempdir().unwrap();
            let ctx = context(dir.path());
            fs::create_dir_all(&ctx.roots.codex_sessions).unwrap();
            for id in ["one", "two"] {
                fs::write(
                    ctx.roots.codex_sessions.join(format!("{id}.jsonl")),
                    format!("{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"{id}\"}}}}\n"),
                )
                .unwrap();
            }
            let names = &ctx.roots.codex_session_index;
            fs::write(names, "{\"id\":\"one\",\"thread_name\":\"Named\"}\n").unwrap();
            let agents = BTreeSet::from([Agent::Codex]);
            let refresh = || crate::refresh(&ctx, &agents, &crate::RefreshOptions::QUERY).unwrap();
            let counts = |result: &crate::Envelope<crate::IndexStats>| {
                let stats = result.data.as_ref().unwrap();
                (stats.reused, stats.reparsed)
            };
            let codes = |result: &crate::Envelope<crate::IndexStats>| -> Vec<String> {
                result.diagnostics.iter().map(|d| d.code.clone()).collect()
            };
            assert_eq!(counts(&refresh()), (0, 2));
            let empty = DiscoveryCache::default();
            let reader = source_for(&ctx.discovery(), Agent::Codex).unwrap();
            let readable = DiscoveryCache {
                by_source: reader
                    .discover_with(&ctx.discovery(), Some(&empty))
                    .unwrap()
                    .sessions
                    .into_iter()
                    .map(|raw| {
                        let cached = crate::CachedSource {
                            key: raw.key,
                            dependencies: raw.dependencies,
                            fingerprint: raw.fingerprint,
                            state: None,
                        };
                        (raw.source, cached)
                    })
                    .collect(),
                verify: false,
            };

            fail_title_reads(1);
            let retried = refresh();
            assert_eq!(FAILING_TITLE_READS.get(), 0);
            assert!(!retried.incomplete, "{:?}", retried.diagnostics);
            assert_eq!(counts(&retried), (2, 0));
            fs::remove_file(names).unwrap();
            fs::create_dir(names).unwrap();
            let mut index = crate::index::IndexSession::open(&ctx).unwrap();
            let failing = index
                .refresh(&agents, &crate::RefreshOptions::QUERY)
                .unwrap();
            assert!(failing.incomplete);
            assert_eq!(codes(&failing), ["source_unavailable"]);
            assert_eq!(failing.diagnostics[0].source.as_deref(), names.to_str());
            assert_eq!(counts(&failing), (2, 0));
            let one = SessionKey {
                agent: Agent::Codex,
                id: "one".into(),
            };
            assert_eq!(
                index.session(&one).unwrap().unwrap().title.as_deref(),
                Some("Named")
            );
            let three = ctx.roots.codex_sessions.join("three.jsonl");
            fs::write(
                &three,
                "{\"type\":\"session_meta\",\"payload\":{\"id\":\"three\"}}\n",
            )
            .unwrap();
            let outage = source_for(&ctx.discovery(), Agent::Codex)
                .unwrap()
                .discover_with(&ctx.discovery(), Some(&readable))
                .unwrap();
            fs::remove_file(&three).unwrap();
            assert_eq!(outage.sessions.len(), 3);
            for raw in &outage.sessions {
                let mark = raw.fingerprint.title_mark.as_deref().unwrap();
                match readable.by_source.get(&raw.source) {
                    Some(cached) => assert_eq!(cached.fingerprint, raw.fingerprint),
                    None => assert_eq!(
                        (raw.key.id.as_str(), mark),
                        ("three", UNAVAILABLE_TITLE_MARK)
                    ),
                }
            }
            drop(index);
            fs::remove_dir(names).unwrap();
            fs::write(names, "{\"id\":\"one\",\"thread_name\":\"Named\"}\n").unwrap();
            let recovered = refresh();
            assert!(!recovered.incomplete, "{:?}", recovered.diagnostics);
            assert_eq!(counts(&recovered), (2, 0));
        }

        fn write_codex(ctx: &Context, id: &str, lines: &[&str]) -> PathBuf {
            let path = ctx.roots.codex_sessions.join(format!("{id}.jsonl"));
            let meta = format!("{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"{id}\"}}}}");
            let text: String = std::iter::once(meta.as_str())
                .chain(lines.iter().copied())
                .flat_map(|line| [line, "\n"])
                .collect();
            fs::create_dir_all(&ctx.roots.codex_sessions).unwrap();
            fs::write(&path, text).unwrap();
            path
        }

        fn codes(result: &crate::Envelope<crate::IndexStats>) -> Vec<&str> {
            result.diagnostics.iter().map(|d| d.code.as_str()).collect()
        }

        fn key(id: &str) -> SessionKey {
            SessionKey {
                agent: Agent::Codex,
                id: id.into(),
            }
        }

        #[test]
        fn malformed_title_lines_do_not_keep_deleted_sessions() {
            let dir = tempfile::tempdir().unwrap();
            let ctx = context(dir.path());
            write_codex(&ctx, "one", &[]);
            let two = write_codex(&ctx, "two", &[]);
            let names = &ctx.roots.codex_session_index;
            fs::write(
                names,
                "{\"id\":\"one\",\"thread_name\":\"Named\"}\nmalformed\n",
            )
            .unwrap();
            File::options()
                .write(true)
                .open(names)
                .unwrap()
                .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(10))
                .unwrap();
            let agents = BTreeSet::from([Agent::Codex]);
            let first = crate::refresh(&ctx, &agents, &crate::RefreshOptions::QUERY).unwrap();
            assert_eq!(codes(&first), ["malformed_metadata"]);
            fs::remove_file(two).unwrap();
            let mut index = crate::index::IndexSession::open(&ctx).unwrap();
            let removed = index
                .refresh(&agents, &crate::RefreshOptions::QUERY)
                .unwrap();
            assert!(removed.incomplete);
            assert_eq!(codes(&removed), ["malformed_metadata"]);
            assert_eq!(removed.data.as_ref().unwrap().removed, 1);
            assert_eq!(index.session(&key("two")).unwrap(), None);
            assert_eq!(
                index
                    .session(&key("one"))
                    .unwrap()
                    .unwrap()
                    .title
                    .as_deref(),
                Some("Named")
            );
        }

        #[test]
        fn rollouts_appended_during_a_title_outage_are_indexed_as_partial() {
            let dir = tempfile::tempdir().unwrap();
            let ctx = context(dir.path());
            let reply = |text: &str| {
                serde_json::json!({"type":"response_item","payload":{"type":"message","role":"user","content":text}}).to_string()
            };
            let first = reply("first message");
            write_codex(&ctx, "one", &[&first]);
            fs::write(
                &ctx.roots.codex_session_index,
                "{\"id\":\"one\",\"thread_name\":\"Named\"}\n",
            )
            .unwrap();
            let agents = BTreeSet::from([Agent::Codex]);
            crate::refresh(&ctx, &agents, &crate::RefreshOptions::QUERY).unwrap();
            let names = &ctx.roots.codex_session_index;
            let saved = fs::read(names).unwrap();
            fs::remove_file(names).unwrap();
            fs::create_dir(names).unwrap();
            let appended = reply("outage needle");
            write_codex(&ctx, "one", &[&first, &appended]);
            let status = || -> String {
                rusqlite::Connection::open(ctx.index_dir.join(crate::index::DATABASE))
                    .unwrap()
                    .query_row("SELECT status FROM sources WHERE id='one'", [], |r| {
                        r.get(0)
                    })
                    .unwrap()
            };
            let mut index = crate::index::IndexSession::open(&ctx).unwrap();
            let outage = index
                .refresh(&agents, &crate::RefreshOptions::QUERY)
                .unwrap();
            assert!(outage.incomplete);
            assert_eq!(codes(&outage), ["source_unavailable"]);
            let counts = outage.data.as_ref().unwrap();
            assert_eq!((counts.reparsed, counts.failed), (1, 1));
            let session = index.session(&key("one")).unwrap().unwrap();
            assert_ne!(session.title_origin, Some(TitleOrigin::Native));
            let mut found = 0;
            index
                .visit_search_documents(Some("outage needle"), &mut |doc| {
                    found += usize::from(doc.text.contains("outage needle"));
                    Ok(())
                })
                .unwrap();
            assert_eq!(found, 1);
            drop(index);
            assert_eq!(status(), "partial");
            fs::remove_dir(names).unwrap();
            fs::write(names, saved).unwrap();
            let mut index = crate::index::IndexSession::open(&ctx).unwrap();
            let recovered = index
                .refresh(&agents, &crate::RefreshOptions::QUERY)
                .unwrap();
            assert!(!recovered.incomplete, "{:?}", recovered.diagnostics);
            assert_eq!(
                index
                    .session(&key("one"))
                    .unwrap()
                    .unwrap()
                    .title
                    .as_deref(),
                Some("Named")
            );
            drop(index);
            assert_eq!(status(), "fresh");
        }

        #[test]
        fn a_title_mark_packed_into_a_stored_signature_reparses_once() {
            let dir = tempfile::tempdir().unwrap();
            let ctx = context(dir.path());
            write_codex(&ctx, "one", &[]);
            fs::write(
                &ctx.roots.codex_session_index,
                "{\"id\":\"one\",\"thread_name\":\"Named\"}\n",
            )
            .unwrap();
            let agents = BTreeSet::from([Agent::Codex]);
            let refresh = || crate::refresh(&ctx, &agents, &crate::RefreshOptions::QUERY).unwrap();
            let counts = |result: &crate::Envelope<crate::IndexStats>| {
                let stats = result.data.as_ref().unwrap();
                (stats.reused, stats.reparsed)
            };
            assert_eq!(counts(&refresh()), (0, 1));
            rusqlite::Connection::open(ctx.index_dir.join(crate::index::DATABASE))
                .unwrap()
                .execute(
                    "UPDATE sources SET fingerprint=json_object('signature',json_extract(fingerprint,'$.signature')||char(10)||'title:'||json_extract(fingerprint,'$.title_mark')) WHERE id='one'",
                    [],
                )
                .unwrap();
            let migrated = refresh();
            assert!(!migrated.incomplete, "{:?}", migrated.diagnostics);
            assert_eq!(counts(&migrated), (0, 1));
            let mut index = crate::index::IndexSession::open(&ctx).unwrap();
            let reused = index
                .refresh(&agents, &crate::RefreshOptions::QUERY)
                .unwrap();
            assert_eq!(counts(&reused), (1, 0));
            assert_eq!(
                index
                    .session(&key("one"))
                    .unwrap()
                    .unwrap()
                    .title
                    .as_deref(),
                Some("Named")
            );
        }
    }
}
