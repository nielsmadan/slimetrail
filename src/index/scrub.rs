use super::{
    IndexSession, STAGING, hooks,
    lineage::{Hidden, Lineages},
    links, lock, postings, schema, search_refresh, store,
};
use crate::{
    Agent, Context, Diagnostic, Error, Exclusions, ForgetCheck, ForgetCheckReason, ForgetOptions,
    ForgetStats, Observer, RefreshEvent, Result, Roots, SessionKey,
    exclude::{Matches, MultiMatcher},
    roots::{AgentRoots, ResolvedStores},
    sources::ConversationLinks,
};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{ErrorKind, Write},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const RECORD: &str = "exclusions.json";

/// What the index holds nothing of, not even in deleted postings or pages. Older versions index
/// without updating the record, so it counts only while its refresh number is the index's own.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    refresh_seq: i64,
    exclusions: Exclusions,
}

fn recorded(directory: &Path, seq: i64) -> Result<Exclusions> {
    let path = directory.join(RECORD);
    if !lock::check_file(&path)? {
        return Ok(Exclusions::default());
    }
    match fs::read(&path) {
        Ok(bytes) => Ok(serde_json::from_slice::<Record>(&bytes)
            .ok()
            .filter(|record| record.refresh_seq == seq)
            .map(|record| record.exclusions)
            .unwrap_or_default()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(Exclusions::default()),
        Err(e) => Err(lock::io(&path, e)),
    }
}

fn record(directory: &Path, exclusions: &Exclusions, refresh_seq: i64) -> Result<()> {
    if exclusions.is_empty() {
        return unrecord(directory);
    }
    let path = directory.join(RECORD);
    let mut file =
        tempfile::NamedTempFile::new_in(directory).map_err(|e| lock::io(directory, e))?;
    file.write_all(&serde_json::to_vec(&Record {
        refresh_seq,
        exclusions: exclusions.clone(),
    })?)
    .and_then(|()| file.as_file().sync_all())
    .map_err(|e| lock::io(&path, e))?;
    file.persist(&path).map_err(|e| lock::io(&path, e.error))?;
    sync(directory)
}

fn unrecord(directory: &Path) -> Result<()> {
    let path = directory.join(RECORD);
    if lock::check_file(&path)? {
        schema::remove(&path)?;
        sync(directory)?;
    }
    Ok(())
}

fn sync(directory: &Path) -> Result<()> {
    File::open(directory)
        .and_then(|file| file.sync_all())
        .map_err(|e| lock::io(directory, e))
}

fn entry_matches_agent(entry: &str, agent: Agent) -> bool {
    entry
        .strip_prefix(agent.as_str())
        .is_some_and(|rest| rest.starts_with(':'))
}

const fn has_db_backed_identity(agent: Agent) -> bool {
    !matches!(
        agent,
        Agent::Claude | Agent::Codex | Agent::Cursor | Agent::Droid | Agent::Pi
    )
}

fn strip_for_drop(exclusions: &Exclusions, db_agents: &BTreeSet<Agent>) -> Result<Exclusions> {
    let mut kept = BTreeSet::new();
    let mut changed = false;
    for entry in exclusions.entries() {
        if Path::new(&entry).is_absolute()
            || db_agents
                .iter()
                .any(|&agent| entry_matches_agent(&entry, agent))
        {
            changed = true;
            continue;
        }
        kept.insert(entry.parse::<SessionKey>()?);
    }
    if changed {
        Ok(Exclusions::new(kept, [])?)
    } else {
        Ok(exclusions.clone())
    }
}

fn codex_twin(source: &str) -> Option<PathBuf> {
    let path = Path::new(source);
    let name = path.file_name()?.to_str()?;
    let twin = name.strip_suffix(".jsonl.zst").map_or_else(
        || {
            name.strip_suffix(".jsonl")
                .map(|stem| format!("{stem}.jsonl.zst"))
        },
        |stem| Some(format!("{stem}.jsonl")),
    )?;
    Some(path.with_file_name(twin))
}

pub(super) fn path_present(path: &Path) -> bool {
    !matches!(
        fs::symlink_metadata(path),
        Err(error) if error.kind() == ErrorKind::NotFound
    )
}

fn source_still_exists(row: &store::DroppedRow, cwd: &Path, seen: &BTreeSet<String>) -> bool {
    let Some(source) = row.unseen_source.as_deref() else {
        return false;
    };
    if source.is_empty() {
        return false;
    }
    if row.key.agent == Agent::Antigravity && source.contains("#session=") {
        return true;
    }
    if path_present(&cwd.join(source)) {
        return true;
    }
    row.key.agent == Agent::Codex
        && codex_twin(source).is_some_and(|twin| {
            !seen.contains(&*twin.to_string_lossy()) && path_present(&cwd.join(&twin))
        })
}

fn retain_after_drop(
    exclusions: &Exclusions,
    cwd: &Path,
    matcher_roots: &[Roots],
    cached_matcher: Option<&MultiMatcher<'_>>,
    dropped: &[store::DroppedRow],
    db_agents: &BTreeSet<Agent>,
    any_source_exists: bool,
) -> Result<Exclusions> {
    if dropped.is_empty() || exclusions.is_empty() {
        return Ok(exclusions.clone());
    }
    let mut remaining = strip_for_drop(exclusions, db_agents)?;
    if remaining.is_empty() {
        return Ok(remaining);
    }
    if any_source_exists {
        return Ok(Exclusions::default());
    }
    let match_rows = |guard: &MultiMatcher<'_>| {
        dropped.iter().fold(Exclusions::default(), |acc, row| {
            acc.union(guard.matching(&row.key, &row.dependencies))
        })
    };
    let matched = cached_matcher
        .filter(|_| remaining == *exclusions)
        .map_or_else(
            || match_rows(&MultiMatcher::new(&remaining, matcher_roots, cwd)),
            match_rows,
        );
    if !matched.is_empty() {
        remaining = remaining.without(&matched);
    }
    Ok(remaining)
}

/// Keeps the record true while a writer adds sessions.
pub(super) struct Cleared {
    directory: PathBuf,
    known: Exclusions,
    seq: i64,
}

impl Cleared {
    pub(super) fn open(ctx: &Context, connection: &Connection) -> Result<Self> {
        let directory = ctx.index_dir.clone();
        let seq = schema::refresh_seq(connection)?;
        let known = recorded(&directory, seq)?;
        if known.is_empty() {
            unrecord(&directory)?;
        }
        schema::guard_secure_writes(connection, !known.is_empty())?;
        Ok(Self {
            directory,
            known,
            seq,
        })
    }

    pub(super) fn advance(&mut self, seq: i64) -> Result<()> {
        self.seq = seq;
        self.record()
    }

    pub(super) fn tracks_drops(&self, ctx: &Context) -> bool {
        !self.known.is_empty() || !ctx.exclusions.is_empty()
    }

    pub(super) fn known(&self) -> Exclusions {
        self.known.clone()
    }

    pub(super) fn admit(
        &mut self,
        ctx: &Context,
        matcher_roots: &[Roots],
        matcher: &mut Option<MultiMatcher<'_>>,
        key: &SessionKey,
        dependencies: &[PathBuf],
    ) -> Result<()> {
        self.admit_with(ctx, matcher_roots, matcher, |matcher| {
            matcher.matching(key, dependencies)
        })
    }

    pub(super) fn admit_parent(
        &mut self,
        ctx: &Context,
        matcher_roots: &[Roots],
        matcher: &mut Option<MultiMatcher<'_>>,
        parent: &SessionKey,
        source: &str,
    ) -> Result<()> {
        if parent.agent != Agent::Antigravity {
            return Ok(());
        }
        self.admit_with(ctx, matcher_roots, matcher, |matcher| {
            matcher.matching_beside(Path::new(source), parent)
        })
    }

    /// For lost text of an Antigravity conversation that can descend from a listed one: takes out the
    /// refs that were not on the list it was last `judged` under.
    pub(super) fn admit_unjudged(
        &mut self,
        matcher: &mut Option<MultiMatcher<'_>>,
        judged: Option<&Exclusions>,
    ) -> Result<()> {
        let ids = antigravity_ids(&self.known)?;
        let open = judged.map_or_else(|| ids.clone(), |list| ids.without(list));
        self.take_out(matcher, &open)
    }

    fn admit_with(
        &mut self,
        ctx: &Context,
        matcher_roots: &[Roots],
        matcher: &mut Option<MultiMatcher<'_>>,
        find: impl Fn(&MultiMatcher<'_>) -> Exclusions,
    ) -> Result<()> {
        if self.known.is_empty() {
            return Ok(());
        }
        let matching = match matcher {
            Some(matcher) => find(matcher),
            None => find(&MultiMatcher::new(&self.known, matcher_roots, &ctx.cwd)),
        };
        self.take_out(matcher, &matching)
    }

    /// Expects `storable` rows, which name nothing on the active list.
    pub(super) fn admit_links(&mut self, index: &IndexSession, rows: &[links::Row]) -> Result<()> {
        let others = self.known.without(&index.context.exclusions);
        if rows.is_empty() || others.is_empty() {
            return Ok(());
        }
        let guards = index.conversation_guards(&others)?;
        let mut conversations = Conversations::new(&guards, Hidden::default());
        let mut matching = Exclusions::default();
        for row in rows {
            for key in row.named() {
                matching =
                    matching.union(conversations.matching(&row.namespace, key, &row.database)?);
            }
        }
        self.take_out(&mut None, &matching)
    }

    fn take_out(
        &mut self,
        matcher: &mut Option<MultiMatcher<'_>>,
        matching: &Exclusions,
    ) -> Result<()> {
        if matching.is_empty() {
            return Ok(());
        }
        *matcher = None;
        let updated = self.known.without(matching);
        self.keep(&updated)
    }

    pub(super) fn record_drops(
        &mut self,
        ctx: &Context,
        matcher_roots: &[Roots],
        matcher: Option<&mut Option<MultiMatcher<'_>>>,
        dropped: &[store::DroppedRow],
        seen: &BTreeSet<String>,
    ) -> Result<()> {
        if dropped.is_empty() {
            return Ok(());
        }
        let any_source_exists = dropped
            .iter()
            .any(|row| source_still_exists(row, &ctx.cwd, seen));
        let db_agents: BTreeSet<Agent> = dropped
            .iter()
            .map(|row| row.key.agent)
            .filter(|&agent| has_db_backed_identity(agent))
            .collect();
        if !self.known.is_empty() {
            let cached = matcher.as_deref().and_then(Option::as_ref);
            let remaining = retain_after_drop(
                &self.known,
                &ctx.cwd,
                matcher_roots,
                cached,
                dropped,
                &db_agents,
                any_source_exists,
            )?;
            if remaining != self.known {
                if let Some(matcher) = matcher {
                    *matcher = None;
                }
                self.keep(&remaining)?;
            }
        }
        Ok(())
    }

    fn keep(&mut self, exclusions: &Exclusions) -> Result<()> {
        self.known.clone_from(exclusions);
        self.record()
    }

    fn record(&self) -> Result<()> {
        record(&self.directory, &self.known, self.seq)
    }
}

/// How long a command waits for other processes, and how long it works on clearing the index.
#[derive(Clone, Copy)]
pub(super) struct Limits {
    pub(super) wait: Duration,
    pub(super) work: Option<Duration>,
}

impl Limits {
    pub(super) const fn waiting(wait: Duration) -> Self {
        Self { wait, work: None }
    }

    pub(super) fn query(wait: Duration) -> Self {
        Self {
            wait,
            work: Some(query_limit()),
        }
    }

    pub(super) fn lock_wait(self) -> Duration {
        self.work.map_or(self.wait, |work| work.min(self.wait))
    }

    pub(super) fn after(self, spent: Duration) -> Self {
        Self {
            work: self.work.map(|work| work.saturating_sub(spent)),
            ..self
        }
    }
}

// Ends before callers that stop a command after five minutes, so that they get the message.
const QUERY_LIMIT: Duration = Duration::from_secs(240);

fn query_limit() -> Duration {
    hooks::number("SLIMETRAIL_TEST_QUERY_LIMIT_MS").map_or(QUERY_LIMIT, Duration::from_millis)
}

pub(super) fn ensure(
    ctx: &Context,
    resolved: &ResolvedStores,
    directory: &Path,
    limits: Limits,
    observer: Option<&dyn Observer>,
) -> Result<Matches> {
    let mut cleared = Matches::default();
    if ctx.exclusions.is_empty() {
        return Ok(cleared);
    }
    sweep_scratch(ctx, resolved)?;
    let started = Instant::now();
    let lease = lock::Lease::shared(directory, limits.lock_wait()).map_err(busy)?;
    let found = Clearing {
        started,
        waiting: started,
        ..Clearing::new(ctx, directory, &lease, limits, observer)
    }
    .run()?;
    cleared.add_entries(&found.matching);
    Ok(cleared)
}

/// Clears the index again for a session that holds `lease` and has no open connection.
pub(super) fn again(
    ctx: &Context,
    lease: &lock::Lease,
    staging: &lock::Staging,
    limits: Limits,
    observer: Option<&dyn Observer>,
) -> Result<()> {
    Clearing {
        purpose: Purpose::Drop {
            own_staging: &staging.path,
        },
        ..Clearing::new(ctx, &ctx.index_dir, lease, limits, observer)
    }
    .run()
    .map(|_| ())
}

pub(super) fn ensure_existing(
    ctx: &Context,
    resolved: &ResolvedStores,
    limits: Limits,
) -> Result<()> {
    if ctx.exclusions.is_empty() {
        return Ok(());
    }
    if !exists(&ctx.cwd.join(&ctx.index_dir))? {
        return sweep_scratch(ctx, resolved);
    }
    let directory = lock::validate(ctx, resolved)?;
    ensure(ctx, resolved, &directory, limits, None)?;
    lock::sweep_existing(&directory.join(STAGING))
}

pub(crate) fn forget(
    ctx: &Context,
    ForgetOptions { wait, observer }: &ForgetOptions<'_>,
) -> Result<ForgetStats> {
    if ctx.exclusions.is_empty() {
        return Ok(ForgetStats::default());
    }
    let resolved = ResolvedStores::resolve(ctx)?;
    sweep_scratch(ctx, &resolved)?;
    if !exists(&ctx.cwd.join(&ctx.index_dir))? {
        return Ok(ForgetStats {
            unmatched: ctx.exclusions.entries(),
            ..ForgetStats::default()
        });
    }
    let directory = lock::validate(ctx, &resolved)?;
    let waiting = Instant::now();
    let lease = lock::Lease::shared(&directory, *wait).map_err(busy)?;
    let found = Clearing {
        purpose: Purpose::Forget,
        waiting,
        ..Clearing::new(ctx, &directory, &lease, Limits::waiting(*wait), *observer)
    }
    .run()?;
    Ok(ForgetStats {
        removed: found.sessions.len() as u64,
        indexes_removed: found.indexes_removed,
        unmatched: ctx.exclusions.clone().without(&found.matching).entries(),
        unrecognized_files: unrecognized(&directory)?,
    })
}

fn sweep_scratch(ctx: &Context, resolved: &ResolvedStores) -> Result<()> {
    if let Some(scratch) = &ctx.scratch_dir
        && exists(&ctx.cwd.join(scratch))?
    {
        lock::sweep_existing(&lock::validate_destination(
            ctx, resolved, scratch, "scratch",
        )?)?;
    }
    Ok(())
}

fn exists(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(lock::io(path, e)),
    }
}

fn clean(exclusions: &Exclusions, directory: &Path) -> Result<bool> {
    schema::preflight(directory)?;
    if !schema::others(directory)?.is_empty()
        || schema::outdated(&directory.join(schema::DATABASE))?
    {
        return Ok(false);
    }
    let Some(connection) = schema::existing(directory)? else {
        return Ok(!schema::leftover(directory)? && recorded(directory, 0)?.covers(exclusions));
    };
    let seq = schema::refresh_seq(&connection)?;
    if !recorded(directory, seq)?.covers(exclusions) {
        return Ok(false);
    }
    let guards = guards(&connection, exclusions)?;
    Ok(listed(&connection, exclusions, &guards)?.is_empty())
}

fn busy(error: Error) -> Error {
    match error {
        Error::IndexBusy => Error::ExclusionsBusy,
        other => other,
    }
}

const RETRY: Duration = Duration::from_millis(250);
const TURN: Duration = Duration::from_secs(1);
const YIELD: Duration = Duration::from_millis(20);
/// Sessions of older versions wait for the writer lock while they keep the index busy: queries for 5 s,
/// `slimetrail index` for an hour.
const HAND_BACK: Duration = Duration::from_secs(6);
const LOOSE_PAGES: u64 = 1000;
const COPY_BYTES_PER_MS: u64 = 200_000;
const LARGE: u64 = 1 << 30;

enum Step {
    Done,
    Merge,
    CheckPostings,
}

/// What a run does at most once.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Once {
    Announce,
    ReportWaiting,
    HandOverEarly,
    HandBackWriter,
}

#[derive(Default)]
struct Found {
    sessions: BTreeSet<SessionKey>,
    matching: Exclusions,
    indexes_removed: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Purpose<'a> {
    List,
    Drop { own_staging: &'a Path },
    Forget,
}

/// Clears the index of the listed sessions and of deleted text. The long parts run beside readers
/// and in committed parts, so several processes can share them and a killed one loses one part.
struct Clearing<'a> {
    ctx: &'a Context,
    directory: &'a Path,
    lease: &'a lock::Lease,
    observer: Option<&'a dyn Observer>,
    limits: Limits,
    purpose: Purpose<'a>,
    started: Instant,
    waiting: Instant,
    /// Kept from the end of the merge to the last step, so that no other process deletes rows there.
    writer: Option<File>,
    /// The state of the full-text index whose postings were checked.
    checked: Option<Vec<u8>>,
    /// The refresh number and the record that this run took back.
    withdrawn: Option<(i64, Exclusions)>,
    turn: Duration,
    pages: i64,
    passes: u32,
    size: u64,
    done: BTreeSet<Once>,
    found: Found,
}

impl<'a> Clearing<'a> {
    fn new(
        ctx: &'a Context,
        directory: &'a Path,
        lease: &'a lock::Lease,
        limits: Limits,
        observer: Option<&'a dyn Observer>,
    ) -> Self {
        let now = Instant::now();
        Self {
            ctx,
            directory,
            lease,
            observer,
            limits,
            purpose: Purpose::List,
            started: now,
            waiting: now,
            writer: None,
            checked: None,
            withdrawn: None,
            turn: TURN,
            pages: postings::part_pages(),
            passes: 0,
            size: 0,
            done: BTreeSet::new(),
            found: Found::default(),
        }
    }

    fn run(mut self) -> Result<Found> {
        let done = self.clear();
        if matches!(done, Err(Error::ExclusionsUnfinished)) {
            // The caller gets the reason it stopped, whatever happens to the lease here. An earlier
            // request may have found another worker that has given up since.
            let _ = self.hand_over();
        }
        done.map(|()| self.found)
    }

    fn clear(&mut self) -> Result<()> {
        loop {
            if self.purpose != Purpose::Forget && clean(&self.ctx.exclusions, self.directory)? {
                return Ok(());
            }
            let step = self.alone()?;
            if self.size >= large()
                && matches!(step, Some(Step::Merge | Step::CheckPostings))
                && self.done.insert(Once::HandOverEarly)
            {
                self.hand_over()?;
            }
            match step {
                Some(Step::Done) => return Ok(()),
                Some(Step::Merge) => self.merge()?,
                Some(Step::CheckPostings) => self.check_postings()?,
                None => {
                    if self.patience().is_zero() {
                        return Err(self.gave_up());
                    }
                    if self.writer.is_some()
                        && self.waiting.elapsed() >= HAND_BACK
                        && self.done.insert(Once::HandBackWriter)
                    {
                        self.writer = None;
                    }
                    continue;
                }
            }
            self.waiting = Instant::now();
        }
    }

    /// The only place that decides whether a command stops before the index is clear.
    fn in_time(&self, needed: Duration) -> Result<()> {
        match self.limits.work {
            Some(limit) if self.started.elapsed() + needed >= limit => {
                Err(Error::ExclusionsUnfinished)
            }
            _ => Ok(()),
        }
    }

    fn time_left(&self) -> Option<Duration> {
        let limit = self.limits.work?;
        Some(limit.saturating_sub(self.started.elapsed()))
    }

    /// How much longer to wait for processes that use the index.
    fn patience(&self) -> Duration {
        let left = self.limits.wait.saturating_sub(self.waiting.elapsed());
        self.time_left().map_or(left, |time| time.min(left))
    }

    fn gave_up(&self) -> Error {
        self.in_time(Duration::ZERO)
            .err()
            .unwrap_or(Error::ExclusionsBusy)
    }

    fn resume(&self) -> Result<()> {
        match self
            .lease
            .resume(self.directory, self.patience().max(RETRY))
        {
            Err(Error::IndexBusy) => Err(self.gave_up()),
            other => other,
        }
    }

    /// Asks the observer to have the clearing finished elsewhere. A query on a large index does so
    /// before the long part, because its caller may stop it at any time.
    fn hand_over(&mut self) -> Result<()> {
        let Some(observer) = self.observer else {
            return Ok(());
        };
        if self.limits.work.is_none() {
            return Ok(());
        }
        let mut ctx = self.ctx.clone();
        ctx.roots = ctx.reader_roots();
        ctx.index_dir = self.directory.into();
        self.writer = None;
        self.lease.release(self.directory)?;
        observer.search_needs_refresh(&ctx, &BTreeSet::new());
        self.resume()
    }

    fn alone(&mut self) -> Result<Option<Step>> {
        let (lease, directory) = (self.lease, self.directory);
        let wait = self.patience().min(RETRY);
        let step = lease.exclusively(directory, wait, || self.step());
        let resumed = self.resume();
        let step = step?;
        resumed?;
        Ok(step)
    }

    /// The caller must be the only process using the index.
    fn step(&mut self) -> Result<Step> {
        let (ctx, directory) = (self.ctx, self.directory);
        schema::preflight(directory)?;
        let staging = directory.join(STAGING);
        let own_staging = match self.purpose {
            Purpose::Drop { own_staging } => Some(own_staging),
            Purpose::List | Purpose::Forget => None,
        };
        lock::clear(&staging, own_staging)?;
        search_refresh::restrict(directory, &ctx.exclusions)?;
        self.found.indexes_removed += remove_other_indexes(directory)?;
        let Some(mut connection) = schema::editable(directory)? else {
            self.found.indexes_removed += u64::from(schema::leftover(directory)?);
            schema::remove_database(directory)?;
            sync(directory)?;
            record(directory, &ctx.exclusions, 0)?;
            return Ok(Step::Done);
        };
        let seq = schema::refresh_seq(&connection)?;
        let mut known = recorded(directory, seq)?;
        schema::guard_secure_writes(&connection, !known.is_empty())?;
        let guards = guards(&connection, &ctx.exclusions)?;
        let listed = listed(&connection, &ctx.exclusions, &guards)?;
        if self.purpose != Purpose::Forget && listed.is_empty() && known.covers(&ctx.exclusions) {
            sync(directory)?;
            return Ok(Step::Done);
        }
        if let Some(observer) = self.observer
            && self.done.insert(Once::Announce)
        {
            observer.observe(RefreshEvent::Clearing);
        }
        if !listed.is_empty() {
            // A row can hold text of a file that has moved to where another entry lists it.
            unrecord(directory)?;
        }
        remove_listed(&mut connection, &ctx.exclusions, &known, &guards, &listed)?;
        if !listed.is_empty() {
            self.withdrawn = Some((seq, std::mem::take(&mut known)));
        }
        self.found.matching =
            std::mem::take(&mut self.found.matching).union(listed.matching.clone());
        self.found.sessions.extend(listed.into_keys());
        hooks::reached("removed");
        self.size = schema::size(&connection)?;
        if merge_left(&connection)? {
            return Ok(Step::Merge);
        }
        let copy = self.purpose == Purpose::Forget || !schema::is_secure_written(&connection)?;
        let only_dropped =
            matches!(self.purpose, Purpose::Drop { .. }) && self.found.sessions.is_empty();
        if (copy || !only_dropped)
            && self.checked.as_ref() != Some(&postings::structure(&connection)?)
        {
            return Ok(Step::CheckPostings);
        }
        let known = known.union(self.still_true(&connection, seq)?);
        if copy {
            self.in_time(Duration::from_millis(self.size / COPY_BYTES_PER_MS))?;
            schema::replace_with_copy(connection, directory, &staging)?;
        } else {
            schema::finalize_in_place(connection, directory)?;
        }
        sync(directory)?;
        hooks::reached("cleaned");
        record(directory, &known.union(ctx.exclusions.clone()), seq)?;
        Ok(Step::Done)
    }

    /// The withdrawn entries hold again once the whole index is checked, unless rows came for them.
    fn still_true(&self, connection: &Connection, seq: i64) -> Result<Exclusions> {
        let Some((_, entries)) = self.withdrawn.as_ref().filter(|(at, _)| *at == seq) else {
            return Ok(Exclusions::default());
        };
        let guards = guards(connection, entries)?;
        let listed = listed(connection, entries, &guards)?;
        Ok(if listed.is_empty() {
            entries.clone()
        } else {
            Exclusions::default()
        })
    }

    /// Waits without the lease, so that a third process can still use the index alone for a moment.
    fn lock_writer(&mut self) -> Result<()> {
        if self.writer.is_some() {
            return Ok(());
        }
        self.lease.release(self.directory)?;
        let wait = self.time_left().unwrap_or(self.limits.wait);
        let (observer, done) = (self.observer, &mut self.done);
        let writer = lock::writer(self.directory, wait, || {
            if let Some(observer) = observer
                && done.insert(Once::ReportWaiting)
            {
                observer.observe(RefreshEvent::Waiting);
            }
        });
        self.waiting = Instant::now();
        let resumed = self.resume();
        self.writer = Some(writer?.ok_or_else(|| self.gave_up())?);
        resumed
    }

    /// The first pass lets other writers in between its turns, if it can go on after they wrote. What
    /// they delete needs another pass, which keeps them out.
    fn merge(&mut self) -> Result<()> {
        loop {
            self.lock_writer()?;
            let quiet = {
                let Some(connection) = schema::editable(self.directory)? else {
                    return Ok(());
                };
                let turn = Instant::now();
                loop {
                    if !merge_left(&connection)? {
                        hooks::reached("merged");
                        return Ok(());
                    }
                    self.in_time(Duration::ZERO)?;
                    self.passes += u32::from(merge_part(&connection, self.pages)?);
                    if turn.elapsed() >= self.turn {
                        break;
                    }
                }
                postings::needs_quiet(&connection)?
            };
            if self.passes < 2 && !quiet {
                self.writer = None;
            }
            self.lease.release(self.directory)?;
            std::thread::sleep(YIELD);
            self.waiting = Instant::now();
            self.resume()?;
        }
    }

    fn check_postings(&mut self) -> Result<()> {
        if self.writer.is_none() {
            // Another process may have finished the clearing meanwhile, so the caller looks again.
            return self.lock_writer();
        }
        let Some(connection) = schema::existing(self.directory)? else {
            return Ok(());
        };
        connection.execute_batch("BEGIN")?;
        if postings::holds_deleted(&connection)? {
            return Ok(());
        }
        let state = postings::structure(&connection)?;
        postings::check(&connection, &|| self.in_time(Duration::ZERO))?;
        self.checked = Some(state);
        hooks::reached("checked");
        Ok(())
    }
}

fn large() -> u64 {
    hooks::number("SLIMETRAIL_TEST_LARGE_INDEX").unwrap_or(LARGE)
}

fn merge_left(connection: &Connection) -> Result<bool> {
    Ok(postings::holds_deleted(connection)? || schema::free_pages(connection)? > LOOSE_PAGES)
}

/// Returns whether the part began a new pass over the full-text index.
fn merge_part(connection: &Connection, pages: i64) -> Result<bool> {
    let began = if postings::holds_deleted(connection)? {
        postings::merge_on(connection, pages)?
    } else {
        schema::reclaim_part(connection)?;
        false
    };
    hooks::reached("merging");
    Ok(began)
}

fn remove_other_indexes(directory: &Path) -> Result<u64> {
    let others = schema::others(directory)?;
    others.iter().try_for_each(|path| schema::remove(path))?;
    let outdated = schema::outdated(&directory.join(schema::DATABASE))?;
    if outdated {
        schema::remove_database(directory)?;
    }
    let databases = others
        .iter()
        .filter(|path| path.extension().is_some_and(|end| end == "sqlite3"))
        .count();
    Ok(databases as u64 + u64::from(outdated))
}

fn unrecognized(directory: &Path) -> Result<Vec<String>> {
    let known = [
        RECORD,
        STAGING,
        lock::LIFECYCLE,
        lock::WRITER,
        search_refresh::LEASE,
        search_refresh::QUEUE,
        search_refresh::QUEUE_LOCK,
    ];
    let mut found = Vec::new();
    for entry in fs::read_dir(directory).map_err(|e| lock::io(directory, e))? {
        let entry = entry.map_err(|e| lock::io(directory, e))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !known.contains(&name.as_str()) && !schema::is_index_file(&name) {
            found.push(entry.path().display().to_string());
        }
    }
    found.sort();
    Ok(found)
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Row {
    namespace: String,
    key: SessionKey,
    source: String,
}

#[derive(Default)]
struct Listed {
    rows: BTreeSet<Row>,
    /// Stored links, each with its database as the source.
    links: BTreeSet<Row>,
    matching: Exclusions,
}

impl Listed {
    fn is_empty(&self) -> bool {
        self.rows.is_empty() && self.links.is_empty()
    }

    fn into_keys(self) -> impl Iterator<Item = SessionKey> {
        self.rows.into_iter().chain(self.links).map(|row| row.key)
    }
}

pub(super) fn lists_antigravity(exclusions: &Exclusions) -> bool {
    antigravity_entries(exclusions).next().is_some()
}

fn antigravity_entries(exclusions: &Exclusions) -> impl Iterator<Item = String> {
    let entries = exclusions.entries().into_iter();
    entries.filter(|entry| entry_matches_agent(entry, Agent::Antigravity))
}

fn antigravity_ids(exclusions: &Exclusions) -> Result<Exclusions> {
    let listed = antigravity_entries(exclusions)
        .map(|entry| entry.parse())
        .collect::<slugline::Result<_>>()?;
    Ok(Exclusions::new(listed, [])?)
}

/// What the list says about Antigravity conversations. Each is matched once.
struct Conversations<'a, 'b> {
    guards: &'a BTreeMap<String, MultiMatcher<'b>>,
    hidden: Hidden,
    matched: BTreeMap<(String, Option<&'a Path>, String), Exclusions>,
}

impl<'a, 'b> Conversations<'a, 'b> {
    fn load<'r>(
        connection: &Connection,
        namespace: Option<&str>,
        exclusions: &Exclusions,
        guards: &'a BTreeMap<String, MultiMatcher<'b>>,
        rows: impl IntoIterator<Item = &'r links::Row>,
    ) -> Result<Self> {
        let hidden = if lists_antigravity(exclusions) {
            let store =
                |namespace: &str, path: &Path| Some(store_of(guards, namespace, path)?.into());
            Lineages::load(connection, namespace, rows, store)?.hidden(exclusions)
        } else {
            Hidden::default()
        };
        Ok(Self::new(guards, hidden))
    }

    const fn new(guards: &'a BTreeMap<String, MultiMatcher<'b>>, hidden: Hidden) -> Self {
        Self {
            guards,
            hidden,
            matched: BTreeMap::new(),
        }
    }

    fn store(&self, namespace: &str, path: &str) -> Option<&'a Path> {
        store_of(self.guards, namespace, Path::new(path))
    }

    /// Notes that no entry covers the session, whose files were part of that check.
    fn settle(&mut self, namespace: &str, key: &SessionKey, source: &str) {
        if let store @ Some(_) = self.store(namespace, source) {
            let conversation = (namespace.to_owned(), store, key.id.clone());
            self.matched.insert(conversation, Exclusions::default());
        }
    }

    fn hiding(&self, namespace: &str, key: &SessionKey, source: &str) -> Result<Exclusions> {
        self.hidden
            .matching(namespace, self.store(namespace, source), &key.id)
    }

    /// The entries that cover or hide a conversation of the folder that holds `path`.
    fn matching(&mut self, namespace: &str, key: &SessionKey, path: &str) -> Result<Exclusions> {
        let store = self.store(namespace, path);
        let hiding = self.hidden.matching(namespace, store, &key.id)?;
        let guard = guard(self.guards, namespace)?;
        let matched = self
            .matched
            .entry((namespace.to_owned(), store, key.id.clone()))
            .or_insert_with_key(|(_, store, _)| guard.matching_in(*store, key));
        Ok(hiding.union(matched.clone()))
    }
}

fn store_of<'a>(
    guards: &'a BTreeMap<String, MultiMatcher<'_>>,
    namespace: &str,
    path: &Path,
) -> Option<&'a Path> {
    guards.get(namespace)?.antigravity_store(path)
}

/// The new links that clearing would leave in the index. Any others would start it again.
pub(super) fn storable(
    connection: &Connection,
    index: &IndexSession,
    new: Vec<ConversationLinks>,
) -> Result<Vec<links::Row>> {
    if new.is_empty() {
        return Ok(Vec::new());
    }
    let exclusions = &index.context.exclusions;
    let namespace = index.namespace_for(Agent::Antigravity);
    let guards = index.conversation_guards(exclusions)?;
    let new: BTreeMap<_, _> = new
        .into_iter()
        .filter_map(|links| links::Row::new(namespace, links))
        .map(|row| (row.database.clone(), row))
        .collect();
    let stored = links::rows(connection, Some(namespace))?;
    let rows = stored
        .iter()
        .filter(|row| !new.contains_key(&row.database))
        .chain(new.values());
    let mut conversations =
        Conversations::load(connection, Some(namespace), exclusions, &guards, rows)?;
    let listed: BTreeSet<_> = links::removable(new.values(), |row, key| {
        conversations.matching(&row.namespace, key, &row.database)
    })?
    .into_iter()
    .map(|(row, _)| row.database.clone())
    .collect();
    Ok(new
        .into_values()
        .filter(|row| !listed.contains(&row.database))
        .collect())
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
enum StoredMetaRoots {
    Agent(AgentRoots),
    Legacy(Box<Roots>),
}

impl StoredMetaRoots {
    fn to_matcher_roots(&self) -> Vec<Roots> {
        match self {
            Self::Agent(agent) => agent.to_matcher_roots(),
            Self::Legacy(roots) => vec![(**roots).clone()],
        }
    }
}

fn guards<'a>(
    connection: &Connection,
    exclusions: &'a Exclusions,
) -> Result<BTreeMap<String, MultiMatcher<'a>>> {
    connection
        .prepare("SELECT namespace,roots FROM meta")?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .map(|row| {
            let (namespace, roots): (String, String) = row?;
            Ok((namespace, guard_for(&roots, exclusions)?))
        })
        .collect()
}

/// The matcher that clearing uses for a namespace, from the roots stored with it.
pub(super) fn guard_for<'a>(roots: &str, exclusions: &'a Exclusions) -> Result<MultiMatcher<'a>> {
    let roots: StoredMetaRoots = serde_json::from_str(roots)?;
    Ok(MultiMatcher::new(
        exclusions,
        &roots.to_matcher_roots(),
        Path::new("/"),
    ))
}

fn guard<'a, 'b>(
    guards: &'a BTreeMap<String, MultiMatcher<'b>>,
    namespace: &str,
) -> Result<&'a MultiMatcher<'b>> {
    guards
        .get(namespace)
        .ok_or_else(|| Error::InvalidArgument("index namespace metadata is inconsistent".into()))
}

pub(super) fn diagnostic_path_matches(source: &str, guard: &MultiMatcher<'_>) -> Exclusions {
    let matching = guard.matching_path(Path::new(source));
    if let Some((path, _)) = source.split_once("#session=") {
        matching.union(guard.matching_path(Path::new(path)))
    } else {
        matching
    }
}

fn listed(
    connection: &Connection,
    exclusions: &Exclusions,
    guards: &BTreeMap<String, MultiMatcher<'_>>,
) -> Result<Listed> {
    let stored = links::rows(connection, None)?;
    let mut conversations = Conversations::load(connection, None, exclusions, guards, &stored)?;
    let mut statement = connection.prepare(
        "SELECT s.namespace,s.agent,s.source,s.id,s.dependencies,s.diagnostics,
                CASE WHEN s.agent='antigravity' THEN json_extract(t.metadata,'$.parent.id') END
         FROM sources s
         LEFT JOIN sessions t
           ON t.namespace=s.namespace AND t.agent=s.agent AND t.id=s.id AND t.source=s.source
         UNION ALL
         SELECT t.namespace,t.agent,t.source,t.id,'[]','[]',
                CASE WHEN t.agent='antigravity' THEN json_extract(t.metadata,'$.parent.id') END
         FROM sessions t
         WHERE NOT EXISTS (
             SELECT 1 FROM sources s
             WHERE s.namespace=t.namespace AND s.agent=t.agent AND s.source=t.source AND s.id=t.id
         )",
    )?;
    let mut rows = statement.query([])?;
    let mut found = Listed::default();
    while let Some(row) = rows.next()? {
        let namespace: String = row.get(0)?;
        let key = SessionKey {
            agent: row.get::<_, String>(1)?.parse::<Agent>()?,
            id: row.get(3)?,
        };
        let dependencies: Vec<PathBuf> = serde_json::from_str(&row.get::<_, String>(4)?)?;
        let source: String = row.get(2)?;
        let guard = guard(guards, &namespace)?;
        let mut matching = guard.matching(&key, &dependencies);
        if key.agent == Agent::Antigravity {
            if matching.is_empty() {
                conversations.settle(&namespace, &key, &source);
            }
            matching = matching.union(conversations.hiding(&namespace, &key, &source)?);
            if let Some(parent) = row.get::<_, Option<String>>(6)? {
                let parent = links::conversation(parent);
                matching = matching.union(conversations.matching(&namespace, &parent, &source)?);
            }
        }
        let diagnostics_raw: String = row.get(5)?;
        if diagnostics_raw != "[]" {
            let diagnostics: Vec<Diagnostic> = serde_json::from_str(&diagnostics_raw)?;
            for diagnostic in diagnostics {
                if let Some(source) = diagnostic.source.as_deref() {
                    matching = matching.union(diagnostic_path_matches(source, guard));
                }
            }
        }
        if !matching.is_empty() {
            found.matching = found.matching.union(matching);
            found.rows.insert(Row {
                namespace,
                key,
                source,
            });
        }
    }
    for (row, matching) in links::removable(&stored, |row, key| {
        conversations.matching(&row.namespace, key, &row.database)
    })? {
        found.matching = found.matching.union(matching);
        found.links.insert(Row {
            namespace: row.namespace.clone(),
            key: row.key(),
            source: row.database.clone(),
        });
    }
    Ok(found)
}

/// Whether the index holds an Antigravity session that can have a listed ancestor unknown to it: its
/// stored links do not lead to the top, and it was last read under a list without these IDs. A failed
/// read judges nothing.
fn unjudged(
    connection: &Connection,
    exclusions: &Exclusions,
    guards: &BTreeMap<String, MultiMatcher<'_>>,
) -> Result<bool> {
    let ids = antigravity_ids(exclusions)?;
    if ids.is_empty() {
        return Ok(false);
    }
    let stored = links::rows(connection, None)?;
    let folder = |namespace: &str, path: &Path| store_of(guards, namespace, path);
    let lineages = Lineages::load(connection, None, &stored, |namespace, path| {
        folder(namespace, path).map(Path::to_path_buf)
    })?;
    let mut statement = connection.prepare(
        "SELECT s.namespace,s.id,s.source,CASE s.status WHEN ?2 THEN '' ELSE s.policy END FROM sources s
         JOIN sessions t ON t.namespace=s.namespace AND t.agent=s.agent AND t.id=s.id AND t.source=s.source
         WHERE s.agent=?1",
    )?;
    let sessions = statement
        .query_map(
            [
                Agent::Antigravity.as_str(),
                store::SourceStatus::Failed.as_str(),
            ],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )?
        .collect::<rusqlite::Result<Vec<(String, String, String, String)>>>()?;
    let policies: BTreeSet<_> = sessions
        .iter()
        .filter(|(namespace, id, source, _)| {
            !lineages.complete(namespace, folder(namespace, Path::new(source)), id)
        })
        .map(|(.., policy)| policy)
        .collect();
    for policy in policies {
        let list = store::stored_policy(connection, policy)?;
        if !list.is_some_and(|list| list.covers(&ids)) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn diagnostic_matches_exclusion(
    diagnostic: &Diagnostic,
    exclusions: &Exclusions,
    guard: &MultiMatcher<'_>,
) -> bool {
    exclusions.mentioned_in(&diagnostic.message)
        || diagnostic.source.as_ref().is_some_and(|source| {
            exclusions.mentioned_in(source) || !diagnostic_path_matches(source, guard).is_empty()
        })
}

fn remove_listed(
    connection: &mut Connection,
    exclusions: &Exclusions,
    known: &Exclusions,
    guards: &BTreeMap<String, MultiMatcher<'_>>,
    listed: &Listed,
) -> Result<()> {
    let transaction = connection.transaction()?;
    schema::ensure_policies(&transaction)?;
    schema::ensure_conversation_links(&transaction)?;
    store::record_policy(&transaction, known)?;
    for row in &listed.rows {
        store::delete_source(&transaction, &row.namespace, row.key.agent, &row.source)?;
    }
    let links = listed.links.iter();
    links::remove(
        &transaction,
        links.map(|row| [row.namespace.as_str(), row.source.as_str()]),
    )?;
    let removed_sources: BTreeSet<&str> =
        listed.rows.iter().map(|row| row.source.as_str()).collect();
    let conversations: BTreeSet<&str> = listed
        .rows
        .iter()
        .chain(&listed.links)
        .filter(|row| row.key.agent == Agent::Antigravity)
        .map(|row| row.key.id.as_str())
        .collect();
    let names_one = |text: &str| conversations.iter().any(|id| text.contains(id));
    store::retain_diagnostics(&transaction, |namespace, diagnostic| {
        let guard = guard(guards, namespace)?;
        Ok(!diagnostic_matches_exclusion(diagnostic, exclusions, guard)
            && !diagnostic
                .source
                .as_deref()
                .is_some_and(|source| removed_sources.contains(source) || names_one(source))
            && !names_one(&diagnostic.message))
    })?;
    store::prune_policies(&transaction)?;
    transaction.commit()?;
    Ok(())
}

pub(crate) fn check(ctx: &Context, wait: Duration) -> Result<ForgetCheck> {
    if ctx.exclusions.is_empty() {
        return Ok(ForgetCheck::clear());
    }
    let resolved = ResolvedStores::resolve(ctx)?;
    let directory = match lock::validate_path(ctx, &resolved, &ctx.index_dir, "index") {
        Ok(directory) => directory,
        Err(Error::Io { .. }) => {
            return Ok(ForgetCheck::not_checked(
                ForgetCheckReason::IndexUnavailable,
            ));
        }
        Err(error) => return Err(error),
    };
    let meta = match fs::symlink_metadata(&directory) {
        Ok(meta) => meta,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(ForgetCheck::clear()),
        Err(_) => {
            return Ok(ForgetCheck::not_checked(
                ForgetCheckReason::IndexUnavailable,
            ));
        }
    };
    if !meta.is_dir() || meta.permissions().mode() & 0o777 != 0o700 {
        return Ok(ForgetCheck::not_checked(
            ForgetCheckReason::IndexUnavailable,
        ));
    }
    Ok(check_directory(&directory, &ctx.exclusions, wait))
}

fn check_directory(directory: &Path, exclusions: &Exclusions, wait: Duration) -> ForgetCheck {
    let started = Instant::now();
    let lifecycle_path = directory.join(lock::LIFECYCLE);
    let writer_path = directory.join(lock::WRITER);
    let lifecycle = match lock::try_shared_existing(&lifecycle_path, wait) {
        Ok(lock::ExistingLock::Missing) => None,
        Ok(lock::ExistingLock::Acquired(file)) => Some(file),
        Ok(lock::ExistingLock::Busy) => {
            return ForgetCheck::not_checked(ForgetCheckReason::IndexBusy);
        }
        Err(_) => return ForgetCheck::not_checked(ForgetCheckReason::IndexUnavailable),
    };
    let left = wait.saturating_sub(started.elapsed());
    let writer = match lock::try_shared_existing(&writer_path, left) {
        Ok(lock::ExistingLock::Missing) => None,
        Ok(lock::ExistingLock::Acquired(file)) => Some(file),
        Ok(lock::ExistingLock::Busy) => {
            return ForgetCheck::not_checked(ForgetCheckReason::IndexBusy);
        }
        Err(_) => return ForgetCheck::not_checked(ForgetCheckReason::IndexUnavailable),
    };

    if let Some(reason) = staging_state(&directory.join(STAGING)) {
        return ForgetCheck::not_checked(reason);
    }
    if schema::preflight(directory).is_err() {
        return ForgetCheck::not_checked(ForgetCheckReason::IndexUnavailable);
    }
    match schema::others(directory) {
        Ok(others) if !others.is_empty() => {
            return ForgetCheck::not_checked(ForgetCheckReason::OtherIndexVersions);
        }
        Ok(_) => {}
        Err(_) => return ForgetCheck::not_checked(ForgetCheckReason::IndexUnavailable),
    }
    match schema::has_active_sidecars(directory) {
        Ok(true) => return ForgetCheck::not_checked(ForgetCheckReason::IndexBusy),
        Ok(false) => {}
        Err(_) => return ForgetCheck::not_checked(ForgetCheckReason::IndexUnavailable),
    }
    if lifecycle.is_none() || writer.is_none() {
        return match schema::leftover(directory) {
            Ok(false) => ForgetCheck::clear(),
            Ok(true) => {
                let started_concurrently = exists(&lifecycle_path).unwrap_or(false)
                    && exists(&writer_path).unwrap_or(false);
                ForgetCheck::not_checked(if started_concurrently {
                    ForgetCheckReason::IndexBusy
                } else {
                    ForgetCheckReason::IndexUnavailable
                })
            }
            Err(_) => ForgetCheck::not_checked(ForgetCheckReason::IndexUnavailable),
        };
    }
    let connection = match schema::open_immutable(directory) {
        Ok(schema::ImmutableOpen::Missing) => {
            return match schema::leftover(directory) {
                Ok(false) => ForgetCheck::clear(),
                Ok(true) => ForgetCheck::not_checked(ForgetCheckReason::IndexBusy),
                Err(_) => ForgetCheck::not_checked(ForgetCheckReason::IndexUnavailable),
            };
        }
        Ok(schema::ImmutableOpen::Uninitialized) | Err(_) => {
            return ForgetCheck::not_checked(ForgetCheckReason::IndexUnavailable);
        }
        Ok(schema::ImmutableOpen::OtherVersion) => {
            return ForgetCheck::not_checked(ForgetCheckReason::OtherIndexVersions);
        }
        Ok(schema::ImmutableOpen::Open(connection)) => connection,
    };
    let Ok(guards) = guards(&connection, exclusions) else {
        return ForgetCheck::not_checked(ForgetCheckReason::IndexUnavailable);
    };
    let Ok(found) = listed(&connection, exclusions, &guards) else {
        return ForgetCheck::not_checked(ForgetCheckReason::IndexUnavailable);
    };
    let sessions: BTreeSet<_> = found.into_keys().collect();
    if !sessions.is_empty() {
        return ForgetCheck::holds(sessions.len() as u64);
    }
    let Ok(seq) = schema::refresh_seq(&connection) else {
        return ForgetCheck::not_checked(ForgetCheckReason::IndexUnavailable);
    };
    let Ok(known) = recorded(directory, seq) else {
        return ForgetCheck::not_checked(ForgetCheckReason::IndexUnavailable);
    };
    if !known.covers(exclusions) {
        return ForgetCheck::not_checked(ForgetCheckReason::NotCleared);
    }
    match unjudged(&connection, exclusions, &guards) {
        Ok(false) => ForgetCheck::clear(),
        Ok(true) => ForgetCheck::not_checked(ForgetCheckReason::NotCleared),
        Err(_) => ForgetCheck::not_checked(ForgetCheckReason::IndexUnavailable),
    }
}

fn staging_state(staging: &Path) -> Option<ForgetCheckReason> {
    match fs::symlink_metadata(staging) {
        Err(e) if e.kind() == ErrorKind::NotFound => None,
        Err(_) => Some(ForgetCheckReason::IndexUnavailable),
        Ok(meta) if !meta.is_dir() || meta.permissions().mode() & 0o777 != 0o700 => {
            Some(ForgetCheckReason::IndexUnavailable)
        }
        Ok(_) => fs::read_dir(staging).map_or(
            Some(ForgetCheckReason::IndexUnavailable),
            |mut entries| {
                entries.next().map(|entry| match entry {
                    Ok(_) => ForgetCheckReason::IndexBusy,
                    Err(_) => ForgetCheckReason::IndexUnavailable,
                })
            },
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{RefreshOptions, testing::context};
    use std::cell::RefCell;

    const WAIT: Duration = Duration::from_millis(500);

    fn exclusions(id: &str) -> Exclusions {
        let list = serde_json::json!({"version": 1, "sessions": [id], "paths": []});
        Exclusions::parse(list.to_string().as_bytes()).unwrap()
    }

    fn indexed(home: &Path) -> Context {
        let ctx = context(home);
        crate::refresh(
            &ctx,
            &BTreeSet::from([Agent::Claude]),
            &RefreshOptions::FULL,
        )
        .unwrap();
        ctx.with_exclusions(exclusions("claude:listed"))
    }

    fn leave_deleted_row(ctx: &Context) {
        let connection = schema::editable(&ctx.index_dir).unwrap().unwrap();
        connection
            .execute_batch(
                "INSERT INTO search_fts(rowid,folded) VALUES(7,'some text');
                DELETE FROM search_fts WHERE rowid=7;",
            )
            .unwrap();
        assert!(merge_left(&connection).unwrap());
    }

    fn free(directory: &Path, name: &str, wait: Duration) -> bool {
        lock::exclusive(&directory.join(name), wait)
            .unwrap()
            .is_some()
    }

    struct Events(std::sync::mpsc::Sender<RefreshEvent>);

    impl Observer for Events {
        fn observe(&self, event: RefreshEvent) {
            self.0.send(event).unwrap();
        }
    }

    #[derive(Default)]
    struct Asked(RefCell<Vec<(BTreeSet<Agent>, bool)>>);

    impl Observer for Asked {
        fn observe(&self, _: RefreshEvent) {}
        fn search_needs_refresh(&self, ctx: &Context, agents: &BTreeSet<Agent>) {
            let free = [lock::LIFECYCLE, lock::WRITER]
                .iter()
                .all(|name| free(&ctx.index_dir, name, Duration::ZERO));
            self.0.borrow_mut().push((agents.clone(), free));
        }
    }

    #[test]
    fn links_that_clearing_would_remove_again_are_not_storable() {
        let dir = tempfile::tempdir().unwrap();
        let listed = "antigravity:top".parse().unwrap();
        let ctx =
            context(dir.path()).with_exclusions(Exclusions::new([listed].into(), []).unwrap());
        let conversations = ctx.roots.antigravity_data.join("conversations");
        fs::create_dir_all(&conversations).unwrap();
        let mut index = IndexSession::open(&ctx).unwrap();
        let agents = BTreeSet::from([Agent::Antigravity]);
        index.refresh(&agents, &RefreshOptions::FULL).unwrap();
        let folder = conversations.to_str().unwrap();
        // Only the index says that `mid` descends from the listed conversation.
        let other = Connection::open(ctx.index_dir.join(super::super::DATABASE)).unwrap();
        let namespace = index.namespace_for(Agent::Antigravity);
        other
            .execute_batch(&format!(
                r#"INSERT INTO sources VALUES('{namespace}','antigravity','{folder}/mid.db','mid','[]','','','fresh',0,'[]',1,NULL);
                INSERT INTO sessions VALUES('{namespace}','antigravity','mid','{folder}/mid.db','{{"parent":{{"agent":"antigravity","id":"top"}}}}');"#
            ))
            .unwrap();

        let storable = |parent: &str| {
            let row = links::tests::row(folder, "leaf", Some(parent), None);
            storable(&other, &index, row.links.into_iter().collect())
                .unwrap()
                .len()
        };

        assert_eq!((storable("mid"), storable("other")), (0, 1));
    }

    #[test]
    fn a_session_below_a_listed_ancestor_is_not_reused() {
        let dir = tempfile::tempdir().unwrap();
        let listed = "antigravity:top".parse().unwrap();
        let ctx =
            context(dir.path()).with_exclusions(Exclusions::new([listed].into(), []).unwrap());
        fs::create_dir_all(ctx.roots.antigravity_data.join("conversations")).unwrap();
        let mut index = IndexSession::open(&ctx).unwrap();
        let agents = BTreeSet::from([Agent::Antigravity]);
        index.refresh(&agents, &RefreshOptions::FULL).unwrap();
        let other = Connection::open(ctx.index_dir.join(super::super::DATABASE)).unwrap();
        for (id, parent) in [("mid", "top"), ("leaf", "mid"), ("loose", "else")] {
            other
                .execute_batch(&format!(
                    r#"INSERT INTO sources VALUES('{0}','antigravity','{id}.pb','{id}','[]','{{"signature":""}}','{1}','fresh',0,'[]',1,NULL);
                    INSERT INTO sessions VALUES('{0}','antigravity','{id}','{id}.pb','{{"parent":{{"agent":"antigravity","id":"{parent}"}}}}');"#,
                    index.namespace_for(Agent::Antigravity),
                    crate::index::policy_hash(&ctx.exclusions).unwrap()
                ))
                .unwrap();
        }

        let cached = store::cache(&other, &index, Agent::Antigravity).unwrap();

        assert_eq!(
            cached.discovery.by_source.keys().collect::<Vec<_>>(),
            ["loose.pb"]
        );
    }

    #[test]
    fn a_query_out_of_time_asks_for_the_clearing_with_no_lock_held() {
        let home = tempfile::tempdir().unwrap();
        let ctx = indexed(home.path());
        leave_deleted_row(&ctx);
        let lease = lock::Lease::shared(&ctx.index_dir, WAIT).unwrap();
        let limits = Limits {
            wait: WAIT,
            work: Some(Duration::ZERO),
        };
        let asked = Asked::default();
        let run = Clearing {
            done: BTreeSet::from([Once::HandOverEarly]),
            ..Clearing::new(&ctx, &ctx.index_dir, &lease, limits, Some(&asked))
        }
        .run();
        assert!(matches!(run, Err(Error::ExclusionsUnfinished)));
        assert_eq!(asked.0.take(), [(BTreeSet::new(), true)]);
        assert!(!free(&ctx.index_dir, lock::LIFECYCLE, Duration::ZERO));
    }

    #[test]
    fn a_process_that_waits_to_merge_leaves_the_index_to_others() {
        let home = tempfile::tempdir().unwrap();
        let ctx = indexed(home.path());
        let writer = lock::exclusive(&ctx.index_dir.join(lock::WRITER), WAIT).unwrap();
        let (sender, events) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let (ctx, limits) = (&ctx, Limits::waiting(lock::WAIT));
            let waits = scope.spawn(move || {
                let observer = Events(sender);
                let lease = lock::Lease::shared(&ctx.index_dir, WAIT).unwrap();
                Clearing::new(ctx, &ctx.index_dir, &lease, limits, Some(&observer))
                    .run()
                    .map(|_| ())
            });
            assert!(matches!(events.recv().unwrap(), RefreshEvent::Clearing));
            assert!(matches!(events.recv().unwrap(), RefreshEvent::Waiting));
            assert!(free(&ctx.index_dir, lock::LIFECYCLE, Duration::ZERO));
            drop(writer);
            waits.join().unwrap().unwrap();
        });
    }

    #[test]
    fn a_second_pass_keeps_other_writers_out() {
        let home = tempfile::tempdir().unwrap();
        let ctx = indexed(home.path());
        leave_deleted_row(&ctx);
        let lease = lock::Lease::shared(&ctx.index_dir, WAIT).unwrap();
        let mut clearing = Clearing {
            turn: Duration::ZERO,
            passes: 1,
            ..Clearing::new(&ctx, &ctx.index_dir, &lease, Limits::waiting(WAIT), None)
        };
        clearing.lock_writer().unwrap();
        std::thread::scope(|scope| {
            let other = scope.spawn(|| free(&ctx.index_dir, lock::WRITER, WAIT));
            clearing.merge().unwrap();
            assert!(!other.join().unwrap());
        });
    }

    #[test]
    fn a_first_pass_over_few_segments_keeps_other_writers_out() {
        let home = tempfile::tempdir().unwrap();
        let ctx = indexed(home.path());
        let text = (0..20_000_u32).fold(String::new(), |text, n| {
            format!("{text} {:x}", n.wrapping_mul(2_654_435_761))
        });
        schema::editable(&ctx.index_dir)
            .unwrap()
            .unwrap()
            .execute("INSERT INTO search_fts(rowid,folded) VALUES(8,?1)", [text])
            .unwrap();
        leave_deleted_row(&ctx);
        let lease = lock::Lease::shared(&ctx.index_dir, WAIT).unwrap();
        let mut clearing = Clearing {
            turn: Duration::ZERO,
            pages: 1,
            ..Clearing::new(&ctx, &ctx.index_dir, &lease, Limits::waiting(WAIT), None)
        };
        clearing.lock_writer().unwrap();
        std::thread::scope(|scope| {
            let other = scope.spawn(|| free(&ctx.index_dir, lock::WRITER, WAIT / 5));
            clearing.merge().unwrap();
            assert!(!other.join().unwrap());
        });
        assert_eq!(clearing.passes, 1);
    }

    #[test]
    fn a_process_that_cannot_use_the_index_alone_hands_the_writer_lock_back() {
        let home = tempfile::tempdir().unwrap();
        let ctx = indexed(home.path());
        let _busy = lock::Lease::shared(&ctx.index_dir, WAIT).unwrap();
        let lease = lock::Lease::shared(&ctx.index_dir, WAIT).unwrap();
        let limits = Limits::waiting(HAND_BACK + WAIT);
        let mut clearing = Clearing::new(&ctx, &ctx.index_dir, &lease, limits, None);
        clearing.lock_writer().unwrap();
        clearing.waiting = Instant::now().checked_sub(HAND_BACK).unwrap();
        assert!(matches!(clearing.clear(), Err(Error::ExclusionsBusy)));
        assert!(free(&ctx.index_dir, lock::WRITER, Duration::ZERO));
    }

    #[test]
    fn a_process_keeps_the_writer_lock_once_it_has_handed_it_back() {
        let home = tempfile::tempdir().unwrap();
        let ctx = indexed(home.path());
        let _busy = lock::Lease::shared(&ctx.index_dir, WAIT).unwrap();
        let lease = lock::Lease::shared(&ctx.index_dir, WAIT).unwrap();
        let limits = Limits::waiting(HAND_BACK + WAIT);
        let mut clearing = Clearing {
            done: BTreeSet::from([Once::HandBackWriter]),
            ..Clearing::new(&ctx, &ctx.index_dir, &lease, limits, None)
        };
        clearing.lock_writer().unwrap();
        clearing.waiting = Instant::now().checked_sub(HAND_BACK).unwrap();
        assert!(matches!(clearing.clear(), Err(Error::ExclusionsBusy)));
        assert!(!free(&ctx.index_dir, lock::WRITER, Duration::ZERO));
    }

    #[test]
    fn a_process_that_got_the_writer_lock_looks_again_before_it_checks() {
        let home = tempfile::tempdir().unwrap();
        let ctx = indexed(home.path());
        let lease = lock::Lease::shared(&ctx.index_dir, WAIT).unwrap();
        let mut clearing = Clearing::new(&ctx, &ctx.index_dir, &lease, Limits::waiting(WAIT), None);
        clearing.check_postings().unwrap();
        assert!(clearing.writer.is_some() && clearing.checked.is_none());
    }

    #[test]
    fn a_query_out_of_time_does_not_begin_a_copy() {
        let home = tempfile::tempdir().unwrap();
        let ctx = indexed(home.path());
        schema::editable(&ctx.index_dir)
            .unwrap()
            .unwrap()
            .execute("DELETE FROM secure_writes", [])
            .unwrap();
        let lease = lock::Lease::shared(&ctx.index_dir, WAIT).unwrap();
        let mut clearing = Clearing::new(&ctx, &ctx.index_dir, &lease, Limits::waiting(WAIT), None);
        clearing.lock_writer().unwrap();
        clearing.check_postings().unwrap();
        clearing.limits.work = Some(Duration::ZERO);
        assert!(matches!(clearing.step(), Err(Error::ExclusionsUnfinished)));
    }

    #[test]
    fn a_command_has_one_time_limit_for_all_its_clearing() {
        let limits = Limits {
            wait: WAIT,
            work: Some(WAIT),
        };
        assert_eq!(limits.after(WAIT / 5).work, Some(WAIT / 5 * 4));
    }

    #[test]
    fn the_first_wait_for_the_index_is_part_of_the_time_limit() {
        let home = tempfile::tempdir().unwrap();
        let ctx = indexed(home.path());
        let resolved = ResolvedStores::resolve(&ctx).unwrap();
        let _alone = lock::exclusive(&ctx.index_dir.join(lock::LIFECYCLE), WAIT)
            .unwrap()
            .unwrap();
        let limits = Limits {
            wait: Duration::from_secs(60),
            work: Some(WAIT),
        };
        let started = Instant::now();
        let done = ensure(&ctx, &resolved, &ctx.index_dir, limits, None);
        assert!(matches!(done, Err(Error::ExclusionsBusy)));
        assert!(started.elapsed() < limits.wait / 2);
    }

    #[test]
    fn rows_deleted_before_the_check_are_merged_first() {
        let home = tempfile::tempdir().unwrap();
        let ctx = indexed(home.path());
        leave_deleted_row(&ctx);
        let lease = lock::Lease::shared(&ctx.index_dir, WAIT).unwrap();
        let mut clearing = Clearing::new(&ctx, &ctx.index_dir, &lease, Limits::waiting(WAIT), None);
        clearing.lock_writer().unwrap();
        clearing.check_postings().unwrap();
        assert_eq!(clearing.checked, None);
        clearing.run().unwrap();
        assert!(clean(&ctx.exclusions, &ctx.index_dir).unwrap());
    }
}
