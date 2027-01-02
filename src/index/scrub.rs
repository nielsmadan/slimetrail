use super::{
    IndexSession, STAGING, hooks,
    lineage::{Hidden, Lineages},
    links, lock, postings, schema, search_refresh, store,
};
use crate::{
    Agent, Context, Diagnostic, Error, Exclusions, ForgetCheck, ForgetCheckReason, ForgetOptions,
    ForgetStats, Observer, RefreshEvent, RefreshMode, RefreshOptions, Result, Roots, SessionKey,
    exclude::MatchCache,
    exclude::MultiMatcher,
    exclude::StoreResolver,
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
    sync::Arc,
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

/// The text of the record, empty without one.
fn stored_record(directory: &Path) -> Result<String> {
    let path = directory.join(RECORD);
    if !lock::check_file(&path)? {
        return Ok(String::new());
    }
    match fs::read(&path) {
        Ok(bytes) => Ok(String::from_utf8(bytes).unwrap_or_default()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(lock::io(&path, e)),
    }
}

fn entries_of(record: &str, seq: i64) -> Exclusions {
    serde_json::from_str::<Record>(record)
        .ok()
        .filter(|record| record.refresh_seq == seq)
        .map(|record| record.exclusions)
        .unwrap_or_default()
}

fn recorded(directory: &Path, seq: i64) -> Result<Exclusions> {
    Ok(entries_of(&stored_record(directory)?, seq))
}

/// The entries that only a drop took out of the record: no row matches them, but text of the dropped
/// session can remain. They count only beside the record they were saved with, which every build
/// rewrites or removes before it changes what the index holds.
fn dropped(connection: &Connection, record: &str) -> Result<Exclusions> {
    Ok(schema::pending_drops(connection)?
        .filter(|drops| !record.is_empty() && drops.record == record)
        .and_then(|drops| serde_json::from_str(&drops.exclusions).ok())
        .unwrap_or_default())
}

/// What the record and the database say together. The connection needs a transaction, or a lock that
/// keeps writers out. The record counts only if it fits what the transaction sees.
struct Proof {
    seq: i64,
    known: Exclusions,
    dropped: Exclusions,
}

fn proof(connection: &Connection, directory: &Path) -> Result<Proof> {
    let seq = schema::refresh_seq(connection)?;
    let record = stored_record(directory)?;
    Ok(Proof {
        seq,
        known: entries_of(&record, seq),
        dropped: dropped(connection, &record)?,
    })
}

fn record(directory: &Path, exclusions: &Exclusions, refresh_seq: i64) -> Result<()> {
    if exclusions.is_empty() {
        return unrecord(directory);
    }
    write_record(directory, &record_text(exclusions, refresh_seq)?)
}

fn record_text(exclusions: &Exclusions, refresh_seq: i64) -> Result<String> {
    Ok(serde_json::to_string(&Record {
        refresh_seq,
        exclusions: exclusions.clone(),
    })?)
}

fn write_record(directory: &Path, text: &str) -> Result<()> {
    let path = directory.join(RECORD);
    let mut file =
        tempfile::NamedTempFile::new_in(directory).map_err(|e| lock::io(directory, e))?;
    file.write_all(text.as_bytes())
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

pub(super) fn may_exist(path: &Path) -> bool {
    !matches!(
        fs::symlink_metadata(path),
        Err(error) if error.kind() == ErrorKind::NotFound
    )
}

/// Whether the file or database that a session was read from is still where it was. In doubt it is not.
pub(super) fn is_visible(cwd: &Path, source: &str) -> bool {
    let file = source
        .split_once("#session=")
        .map_or(source, |(database, _)| database);
    fs::symlink_metadata(cwd.join(file)).is_ok()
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
    if may_exist(&cwd.join(source)) {
        return true;
    }
    row.key.agent == Agent::Codex
        && codex_twin(source).is_some_and(|twin| {
            !seen.contains(&*twin.to_string_lossy()) && may_exist(&cwd.join(&twin))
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

/// Keeps the record and the pending drops true while a writer adds sessions.
pub(super) struct Cleared {
    directory: PathBuf,
    known: Exclusions,
    dropped: Exclusions,
    seq: i64,
    unsaved: bool,
    /// No record is on disk until the pending drops that lost an entry are saved.
    withheld: bool,
}

impl Cleared {
    pub(super) fn open(ctx: &Context, connection: &Connection) -> Result<Self> {
        let directory = ctx.index_dir.clone();
        let Proof {
            seq,
            known,
            dropped,
        } = proof(connection, &directory)?;
        if known.is_empty() && dropped.is_empty() {
            unrecord(&directory)?;
        }
        schema::guard_secure_writes(connection, !known.is_empty())?;
        Ok(Self {
            directory,
            known,
            dropped,
            seq,
            unsaved: true,
            withheld: false,
        })
    }

    pub(super) fn advance(&mut self, seq: i64) -> Result<()> {
        self.seq = seq;
        self.record()
    }

    /// Saves the pending drops beside the current record. Expects that no transaction is open: until
    /// this commits, they do not count, and commands with a list wait.
    pub(super) fn save_drops(&mut self, connection: &Connection) -> Result<()> {
        debug_assert!(connection.is_autocommit());
        if !self.unsaved {
            return Ok(());
        }
        if self.dropped.is_empty() {
            schema::remove_pending_drops(connection)?;
        } else {
            let drops = schema::PendingDrops {
                record: record_text(&self.known, self.seq)?,
                exclusions: serde_json::to_string(&self.dropped)?,
            };
            schema::save_pending_drops(connection, self.seq, &drops)?;
        }
        if std::mem::take(&mut self.withheld) {
            self.record()?;
        }
        self.unsaved = false;
        Ok(())
    }

    pub(super) fn tracks_drops(&self, ctx: &Context) -> bool {
        self.tracks_entries() || !ctx.exclusions.is_empty()
    }

    pub(super) const fn known(&self) -> &Exclusions {
        &self.known
    }

    fn tracks_entries(&self) -> bool {
        !(self.known.is_empty() && self.dropped.is_empty())
    }

    /// The entries that a session must not match when it is added.
    pub(super) fn tracked(&self) -> Exclusions {
        self.known.clone().union(self.dropped.clone())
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
    /// refs that were not unconditionally judged under its previous list.
    pub(super) fn admit_unjudged(
        &mut self,
        matcher: &mut Option<MultiMatcher<'_>>,
        judged: Option<&store::Judged>,
    ) -> Result<()> {
        let drop = antigravity_keys(&self.tracked())?
            .into_iter()
            .filter(|key| !judged.is_some_and(|judged| judged.judges_unconditionally(key)))
            .collect();
        let open = Exclusions::new(drop, [])?;
        self.take_out(matcher, &open)
    }

    fn admit_with(
        &mut self,
        ctx: &Context,
        matcher_roots: &[Roots],
        matcher: &mut Option<MultiMatcher<'_>>,
        find: impl Fn(&MultiMatcher<'_>) -> Exclusions,
    ) -> Result<()> {
        if !self.tracks_entries() {
            return Ok(());
        }
        let matching = matcher.as_ref().map_or_else(
            || find(&MultiMatcher::new(&self.tracked(), matcher_roots, &ctx.cwd)),
            &find,
        );
        self.take_out(matcher, &matching)
    }

    /// Expects `storable` rows, which name nothing on the active list.
    pub(super) fn admit_links(&mut self, index: &IndexSession, rows: &[links::Row]) -> Result<()> {
        let others = self.tracked().without(&index.context.exclusions);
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
        let dropped = self.dropped.without(matching);
        self.withheld |= dropped != self.dropped;
        self.dropped = dropped;
        self.known = self.known.without(matching);
        self.record()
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
                let taken = self.known.without(&remaining);
                self.dropped = std::mem::take(&mut self.dropped).union(taken);
                self.known = remaining;
                self.record()?;
            }
        }
        Ok(())
    }

    fn record(&mut self) -> Result<()> {
        self.unsaved = true;
        if self.withheld || !self.tracks_entries() {
            return unrecord(&self.directory);
        }
        write_record(&self.directory, &record_text(&self.known, self.seq)?)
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

/// What a command does when only drops are left to clear.
#[derive(Clone, Copy)]
pub(super) enum Drops<'a> {
    Clear,
    /// Asks the observer to have another process clear them.
    HandOver(&'a dyn Observer),
}

impl<'a> Drops<'a> {
    /// A full refresh clears them itself.
    pub(super) fn of(refresh: &RefreshOptions<'a>) -> Self {
        match (refresh.mode, refresh.observer) {
            (RefreshMode::Query, Some(observer)) => Self::HandOver(observer),
            _ => Self::Clear,
        }
    }

    /// Nobody asks again once the time for the clearing is over.
    pub(super) fn within(self, limits: Limits) -> Self {
        if limits.work.is_some_and(|left| left.is_zero()) {
            Self::Clear
        } else {
            self
        }
    }
}

pub(super) type StandingCaches = Option<(i64, Vec<Arc<MatchCache>>)>;

#[derive(Default)]
pub(super) struct Ensured {
    /// The entries that matched something in the index.
    pub(super) matching: Exclusions,
    /// Another process clears what only drops left behind.
    pub(super) in_background: bool,
    pub(super) caches: StandingCaches,
}

#[derive(Clone, Copy)]
pub(super) struct CallerScope<'a> {
    pub(super) namespace: &'a str,
    pub(super) roots: &'a [Roots],
    pub(super) cwd: &'a Path,
}

pub(super) fn ensure(
    ctx: &Context,
    resolved: &ResolvedStores,
    directory: &Path,
    limits: Limits,
    observer: Option<&dyn Observer>,
    mut drops: Drops<'_>,
    caller: Option<CallerScope<'_>>,
) -> Result<Ensured> {
    let mut ensured = Ensured::default();
    if ctx.exclusions.is_empty() {
        return Ok(ensured);
    }
    sweep_scratch(ctx, resolved)?;
    let started = Instant::now();
    let lease = lock::Lease::shared(directory, limits.lock_wait()).map_err(busy)?;
    let mut waiting = started;
    loop {
        let found = Clearing {
            started,
            waiting,
            leaves_drops: matches!(drops, Drops::HandOver(_)),
            caller,
            ..Clearing::new(ctx, directory, &lease, limits, observer)
        }
        .run()?;
        ensured.matching = ensured.matching.union(found.matching);
        ensured.caches = found.caches;
        let (true, Drops::HandOver(observer)) = (found.left_drops, drops) else {
            return Ok(ensured);
        };
        match hand_over(
            ctx,
            directory,
            &lease,
            limits.after(started.elapsed()),
            observer,
        )? {
            HandedOver::Clearing => {
                ensured.in_background = true;
                return Ok(ensured);
            }
            HandedOver::Hidden => drops = drops.within(limits.after(started.elapsed())),
            HandedOver::Declined => drops = Drops::Clear,
        }
        waiting = Instant::now();
    }
}

pub(super) enum HandedOver {
    /// Another process clears, and only drops are left.
    Clearing,
    /// Another process clears, but somebody wrote meanwhile. The caller looks again what is left.
    Hidden,
    /// Nobody else clears.
    Declined,
}

/// Asks for another process to clear what only drops left behind. Expects that the caller has no open
/// connection, and gives the lease up for the call.
pub(super) fn hand_over(
    ctx: &Context,
    directory: &Path,
    lease: &lock::Lease,
    limits: Limits,
    observer: &dyn Observer,
) -> Result<HandedOver> {
    let started = Instant::now();
    lease.release(directory)?;
    let taken_on = observer.start_clearing(&for_worker(ctx, directory));
    lease
        .resume(directory, limits.after(started.elapsed()).lock_wait())
        .map_err(busy)?;
    Ok(if !taken_on {
        HandedOver::Declined
    } else if standing(&ctx.exclusions, directory)? == Standing::OnlyDrops {
        HandedOver::Clearing
    } else {
        HandedOver::Hidden
    })
}

fn for_worker(ctx: &Context, directory: &Path) -> Context {
    let mut ctx = ctx.clone();
    ctx.roots = ctx.reader_roots();
    ctx.index_dir = directory.into();
    ctx
}

/// Clears the index again for a session that holds `lease` and has no open connection. Returns whether
/// it left drops for another process to clear.
pub(super) fn again(
    ctx: &Context,
    lease: &lock::Lease,
    staging: &lock::Staging,
    limits: Limits,
    observer: Option<&dyn Observer>,
    drops: Drops<'_>,
) -> Result<bool> {
    let found = Clearing {
        purpose: Purpose::Drop {
            own_staging: &staging.path,
        },
        leaves_drops: matches!(drops, Drops::HandOver(_)),
        ..Clearing::new(ctx, &ctx.index_dir, lease, limits, observer)
    }
    .run()?;
    Ok(found.left_drops)
}

/// Returns whether another process clears what only drops left behind.
pub(super) fn ensure_existing(
    ctx: &Context,
    resolved: &ResolvedStores,
    limits: Limits,
    drops: Drops<'_>,
) -> Result<bool> {
    if ctx.exclusions.is_empty() {
        return Ok(false);
    }
    if !exists(&ctx.cwd.join(&ctx.index_dir))? {
        sweep_scratch(ctx, resolved)?;
        return Ok(false);
    }
    let directory = lock::validate(ctx, resolved)?;
    let ensured = ensure(ctx, resolved, &directory, limits, None, drops, None)?;
    lock::sweep_existing(&directory.join(STAGING))?;
    Ok(ensured.in_background)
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

/// What the files prove about a list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Standing {
    Clear,
    /// No row matches the list, and what is left to clear comes from drops alone.
    OnlyDrops,
    /// Everything else, also if in doubt.
    Unclear,
}

pub(super) fn standing(exclusions: &Exclusions, directory: &Path) -> Result<Standing> {
    standing_cached(exclusions, directory, None).map(|(state, _)| state)
}

fn standing_cached(
    exclusions: &Exclusions,
    directory: &Path,
    caller: Option<CallerScope<'_>>,
) -> Result<(Standing, StandingCaches)> {
    schema::preflight(directory)?;
    if !schema::others(directory)?.is_empty()
        || schema::outdated(&directory.join(schema::DATABASE))?
    {
        return Ok((Standing::Unclear, None));
    }
    let Some(connection) = schema::existing(directory)? else {
        let clear = !schema::leftover(directory)? && recorded(directory, 0)?.covers(exclusions);
        return Ok((
            if clear {
                Standing::Clear
            } else {
                Standing::Unclear
            },
            None,
        ));
    };
    connection.execute_batch("BEGIN")?;
    let Proof {
        seq,
        known,
        dropped,
    } = proof(&connection, directory)?;
    let standing = if known.covers(exclusions) {
        Standing::Clear
    } else if known.union(dropped).covers(exclusions) && schema::is_secure_written(&connection)? {
        Standing::OnlyDrops
    } else {
        return Ok((Standing::Unclear, None));
    };
    let guards = guards_for(&connection, exclusions, caller)?;
    let empty = listed(&connection, exclusions, &guards)?.is_empty();
    let caches = (empty && standing == Standing::Clear).then(|| {
        (
            seq,
            guards.values().filter_map(MultiMatcher::cache).collect(),
        )
    });
    Ok((if empty { standing } else { Standing::Unclear }, caches))
}

/// Like [`standing`], but cheap while no drops are pending.
pub(super) fn only_drops(exclusions: &Exclusions, directory: &Path) -> Result<bool> {
    let Some(connection) = schema::existing(directory)? else {
        return Ok(false);
    };
    connection.execute_batch("BEGIN")?;
    let Proof { known, dropped, .. } = proof(&connection, directory)?;
    drop(connection);
    Ok(!dropped.is_empty()
        && !known.covers(exclusions)
        && standing(exclusions, directory)? == Standing::OnlyDrops)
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
    left_drops: bool,
    caches: StandingCaches,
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
    /// Stops where only drops are left to clear, which another process can do.
    leaves_drops: bool,
    caller: Option<CallerScope<'a>>,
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
            leaves_drops: false,
            caller: None,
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
            if self.purpose != Purpose::Forget {
                let (state, caches) =
                    standing_cached(&self.ctx.exclusions, self.directory, self.caller)?;
                match state {
                    Standing::Clear => {
                        self.found.caches = caches;
                        return Ok(());
                    }
                    Standing::OnlyDrops if self.leaves_drops => {
                        self.found.left_drops = true;
                        return Ok(());
                    }
                    Standing::OnlyDrops | Standing::Unclear => {}
                }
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
        let ctx = for_worker(self.ctx, self.directory);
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
        search_refresh::restrict(directory, &ctx.exclusions).map_err(busy)?;
        self.found.indexes_removed += remove_other_indexes(directory)?;
        let Some(mut connection) = schema::editable(directory)? else {
            self.found.indexes_removed += u64::from(schema::leftover(directory)?);
            schema::remove_database(directory)?;
            sync(directory)?;
            record(directory, &ctx.exclusions, 0)?;
            return Ok(Step::Done);
        };
        let Proof {
            seq,
            mut known,
            mut dropped,
        } = proof(&connection, directory)?;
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
            dropped = Exclusions::default();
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
        let known = known.union(dropped);
        let only_dropped = self.found.sessions.is_empty()
            && (matches!(self.purpose, Purpose::Drop { .. }) || known.covers(&ctx.exclusions));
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
        // The new record already ends the pending drops. The next refresh empties a table left here.
        let _ = schema::editable(directory)
            .and_then(|left| left.map_or(Ok(()), |left| schema::remove_pending_drops(&left)));
        search_refresh::reset_workers(directory);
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

    /// Another process can prove meanwhile that only drops are left. A refresh does so a moment after
    /// it took them out of the record.
    fn may_leave(&self) -> Result<bool> {
        Ok(self.leaves_drops && only_drops(&self.ctx.exclusions, self.directory)?)
    }

    /// Waits without the lease, so that a third process can still use the index alone for a moment.
    /// Without a writer afterwards, the caller looks again what is left to do.
    fn lock_writer(&mut self) -> Result<()> {
        if self.writer.is_some() {
            return Ok(());
        }
        self.lease.release(self.directory)?;
        let started = Instant::now();
        let wait = self.time_left().unwrap_or(self.limits.wait);
        let writer = loop {
            let left = wait.saturating_sub(started.elapsed());
            let turn = if self.leaves_drops { RETRY } else { left };
            let (observer, done) = (self.observer, &mut self.done);
            let writer = lock::writer(self.directory, left.min(turn), || {
                if let Some(observer) = observer
                    && done.insert(Once::ReportWaiting)
                {
                    observer.observe(RefreshEvent::Waiting);
                }
            })?;
            if writer.is_some() || left <= turn {
                break writer;
            }
            if self.lease.resume(self.directory, Duration::ZERO).is_ok() {
                if standing(&self.ctx.exclusions, self.directory)? != Standing::Unclear {
                    self.waiting = Instant::now();
                    return Ok(());
                }
                self.lease.release(self.directory)?;
            }
        };
        self.waiting = Instant::now();
        let resumed = self.resume();
        self.writer = Some(writer.ok_or_else(|| self.gave_up())?);
        resumed
    }

    /// The first pass lets other writers in between its turns, if it can go on after they wrote. What
    /// they delete needs another pass, which keeps them out.
    fn merge(&mut self) -> Result<()> {
        loop {
            self.lock_writer()?;
            if self.writer.is_none() || self.may_leave()? {
                self.writer = None;
                return Ok(());
            }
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

fn antigravity_keys(exclusions: &Exclusions) -> Result<BTreeSet<SessionKey>> {
    Ok(antigravity_entries(exclusions)
        .map(|entry| entry.parse())
        .collect::<slugline::Result<_>>()?)
}

fn antigravity_ids(exclusions: &Exclusions) -> Result<Exclusions> {
    Ok(Exclusions::new(antigravity_keys(exclusions)?, [])?)
}

/// What the list says about Antigravity conversations. Each is matched once.
struct Conversations<'a, 'b> {
    guards: &'a BTreeMap<String, MultiMatcher<'b>>,
    hidden: Hidden,
    matched: BTreeMap<(String, Option<&'a Path>, String), Exclusions>,
    stores: StoreResolver,
}

impl<'a, 'b> Conversations<'a, 'b> {
    fn load<'r>(
        connection: &Connection,
        namespace: Option<&str>,
        exclusions: &Exclusions,
        guards: &'a BTreeMap<String, MultiMatcher<'b>>,
        rows: impl IntoIterator<Item = &'r links::Row>,
    ) -> Result<Self> {
        let mut stores = StoreResolver::default();
        let hidden = if lists_antigravity(exclusions) {
            let store = |namespace: &str, path: &Path| {
                Some(store_of_with(guards, &mut stores, namespace, path)?.into())
            };
            Lineages::load(connection, namespace, rows, store)?.hidden(exclusions)
        } else {
            Hidden::default()
        };
        Ok(Self {
            guards,
            hidden,
            matched: BTreeMap::new(),
            stores,
        })
    }

    fn new(guards: &'a BTreeMap<String, MultiMatcher<'b>>, hidden: Hidden) -> Self {
        Self {
            guards,
            hidden,
            matched: BTreeMap::new(),
            stores: StoreResolver::default(),
        }
    }

    fn store(&mut self, namespace: &str, path: &str) -> Option<&'a Path> {
        store_of_with(self.guards, &mut self.stores, namespace, Path::new(path))
    }

    /// Notes that no entry covers the session, whose files were part of that check.
    fn settle_in(&mut self, namespace: &str, key: &SessionKey, store: Option<&'a Path>) {
        if store.is_some() {
            let conversation = (namespace.to_owned(), store, key.id.clone());
            self.matched.insert(conversation, Exclusions::default());
        }
    }

    fn hiding_in(
        &self,
        namespace: &str,
        key: &SessionKey,
        store: Option<&'a Path>,
    ) -> Result<Exclusions> {
        self.hidden.matching(namespace, store, &key.id)
    }

    fn matching_in(
        &mut self,
        namespace: &str,
        key: &SessionKey,
        store: Option<&'a Path>,
    ) -> Result<Exclusions> {
        let hiding = self.hidden.matching(namespace, store, &key.id)?;
        let guard = guard(self.guards, namespace)?;
        let matched = self
            .matched
            .entry((namespace.to_owned(), store, key.id.clone()))
            .or_insert_with_key(|(_, store, _)| guard.matching_in(*store, key));
        Ok(hiding.union(matched.clone()))
    }

    /// The entries that cover or hide a conversation of the folder that holds `path`.
    fn matching(&mut self, namespace: &str, key: &SessionKey, path: &str) -> Result<Exclusions> {
        let store = self.store(namespace, path);
        self.matching_in(namespace, key, store)
    }
}

fn store_of_with<'a>(
    guards: &'a BTreeMap<String, MultiMatcher<'_>>,
    stores: &mut StoreResolver,
    namespace: &str,
    path: &Path,
) -> Option<&'a Path> {
    stores.resolve_in(guards.get(namespace)?, namespace, path)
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
    guards_for(connection, exclusions, None)
}

fn guards_for<'a>(
    connection: &Connection,
    exclusions: &'a Exclusions,
    caller: Option<CallerScope<'_>>,
) -> Result<BTreeMap<String, MultiMatcher<'a>>> {
    connection
        .prepare("SELECT namespace,roots FROM meta")?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .map(|row| {
            let (namespace, roots): (String, String) = row?;
            let matcher = match caller.filter(|caller| caller.namespace == namespace) {
                Some(caller) => guard_for_caller(&roots, exclusions, caller)?,
                None => guard_for(&roots, exclusions)?,
            };
            Ok((namespace, matcher))
        })
        .collect()
}

fn guard_for_caller<'a>(
    roots: &str,
    exclusions: &'a Exclusions,
    caller: CallerScope<'_>,
) -> Result<MultiMatcher<'a>> {
    let parsed: StoredMetaRoots = serde_json::from_str(roots)?;
    if let StoredMetaRoots::Legacy(meta_roots) = &parsed
        && caller.roots.len() == 1
    {
        let meta_safe = crate::roots::safe_matcher_root(meta_roots);
        if let Ok(meta_id) = crate::roots::matcher_root_identity(&meta_safe, Path::new("/")) {
            let caller_matcher = MultiMatcher::cached(exclusions, caller.roots, caller.cwd);
            if caller_matcher
                .cache()
                .is_some_and(|cache| cache.matches_identities(&[meta_id]))
            {
                return Ok(caller_matcher);
            }
        }
    }
    Ok(MultiMatcher::cached(
        exclusions,
        &parsed.to_matcher_roots(),
        Path::new("/"),
    ))
}

/// The matcher that clearing uses for a namespace, from the roots stored with it.
pub(super) fn guard_for<'a>(roots: &str, exclusions: &'a Exclusions) -> Result<MultiMatcher<'a>> {
    let roots: StoredMetaRoots = serde_json::from_str(roots)?;
    Ok(MultiMatcher::cached(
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
            let store = conversations.store(&namespace, &source);
            if matching.is_empty() {
                conversations.settle_in(&namespace, &key, store);
            }
            matching = matching.union(conversations.hiding_in(&namespace, &key, store)?);
            if let Some(parent) = row.get::<_, Option<String>>(6)? {
                let parent = links::conversation(parent);
                matching = matching.union(conversations.matching_in(&namespace, &parent, store)?);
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

fn policy_judges(
    connection: &Connection,
    namespace: &str,
    policy: &str,
    complete: bool,
    exclusions: &Exclusions,
    ids: &Exclusions,
) -> Result<bool> {
    if policy.is_empty() {
        return Ok(false);
    }
    if complete && policy == store::empty_policy() {
        return Ok(true);
    }
    let Some(list) = store::stored_policy(connection, policy)? else {
        return Ok(false);
    };
    let matched = store::policy_matched(connection, namespace, policy, &list)?;
    Ok((complete || list.covers(ids)) && store::policy_covers(exclusions, &matched))
}

/// Whether the index holds an Antigravity session that can have a listed ancestor unknown to it: its
/// stored links do not lead to the top and its last list did not cover these IDs, or a matched entry
/// of its last list is absent from `exclusions` and could have hidden an intermediate ancestor. A
/// failed read judges nothing.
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
    let mut resolver = StoreResolver::default();
    let lineages = Lineages::load(connection, None, &stored, |namespace, path| {
        store_of_with(guards, &mut resolver, namespace, path).map(Path::to_path_buf)
    })?;
    let mut statement = connection.prepare(
        "SELECT t.namespace,t.id,t.source,CASE WHEN s.status IN (?2,?3) THEN s.policy ELSE '' END
         FROM sessions t
         LEFT JOIN sources s ON s.namespace=t.namespace AND s.agent=t.agent AND s.id=t.id AND s.source=t.source
         WHERE t.agent=?1",
    )?;
    let sessions = statement
        .query_map(
            [
                Agent::Antigravity.as_str(),
                store::SourceStatus::Fresh.as_str(),
                store::SourceStatus::Partial.as_str(),
            ],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )?
        .collect::<rusqlite::Result<Vec<(String, String, String, String)>>>()?;
    let policies: BTreeSet<_> = sessions
        .iter()
        .map(|(namespace, id, source, policy)| {
            let store = store_of_with(guards, &mut resolver, namespace, Path::new(source));
            let complete = lineages.complete(namespace, store, id);
            (namespace.as_str(), policy.as_str(), complete)
        })
        .collect();
    for (namespace, policy, complete) in policies {
        if !policy_judges(connection, namespace, policy, complete, exclusions, &ids)? {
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
    schema::ensure_policy_matches(&transaction)?;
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
    store::prune_policy_matches(&transaction)?;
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
    use crate::{Admission, BuildPolicy, RefreshOptions, testing::context};
    use std::cell::{Cell, RefCell};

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

    /// Runs `clears` when it is asked for a clearing, and `waits` when a refresh waits for the writer.
    struct Prompted<'a> {
        clears: &'a dyn Fn() -> bool,
        waits: &'a dyn Fn(),
    }

    impl Observer for Prompted<'_> {
        fn observe(&self, event: RefreshEvent) {
            if event == RefreshEvent::Waiting {
                (self.waits)();
            }
        }
        fn start_clearing(&self, ctx: &Context) -> bool {
            assert!(free(&ctx.index_dir, lock::LIFECYCLE, Duration::ZERO));
            (self.clears)()
        }
    }

    /// At `event`, another process proves that only drops are left.
    struct Proven<'a> {
        ctx: &'a Context,
        event: RefreshEvent,
    }

    impl Observer for Proven<'_> {
        fn observe(&self, event: RefreshEvent) {
            if event == self.event {
                leave_drops(self.ctx);
            }
        }
        fn start_clearing(&self, _: &Context) -> bool {
            true
        }
    }

    fn options(observer: &dyn Observer) -> RefreshOptions<'_> {
        RefreshOptions {
            observer: Some(observer),
            ..RefreshOptions::QUERY
        }
    }

    fn leave_drops(ctx: &Context) {
        let connection = schema::editable(&ctx.index_dir).unwrap().unwrap();
        let seq = schema::refresh_seq(&connection).unwrap();
        let record = record_text(&Exclusions::default(), seq).unwrap();
        write_record(&ctx.index_dir, &record).unwrap();
        let drops = schema::PendingDrops {
            record,
            exclusions: serde_json::to_string(&ctx.exclusions).unwrap(),
        };
        schema::save_pending_drops(&connection, seq, &drops).unwrap();
    }

    #[test]
    fn a_session_opened_while_another_process_clears_only_drops_is_clearing() {
        let home = tempfile::tempdir().unwrap();
        let ctx = indexed(home.path());
        leave_drops(&ctx);
        let observer = Prompted {
            clears: &|| true,
            waits: &|| (),
        };
        let index = IndexSession::open_for(&ctx, &options(&observer)).unwrap();
        assert!(index.clearing);
        assert_eq!(
            standing(&ctx.exclusions, &ctx.index_dir).unwrap(),
            Standing::OnlyDrops
        );
    }

    /// What happens while a query asks for another process, and what that answers.
    type During<'a> = (&'a str, &'a dyn Fn(&Context) -> bool);

    #[test]
    fn a_session_is_clearing_only_if_the_proof_outlasts_the_hand_over() {
        let clear = |ctx: &Context| crate::refresh(ctx, &BTreeSet::new(), &RefreshOptions::FULL);
        let cases: [During<'_>; 3] = [
            ("declined", &|_| false),
            ("proof lost", &|ctx| unrecord(&ctx.index_dir).is_ok()),
            ("finished meanwhile", &|ctx| clear(ctx).is_ok()),
        ];
        for (name, during) in cases {
            let home = tempfile::tempdir().unwrap();
            let ctx = indexed(home.path());
            leave_drops(&ctx);
            let observer = Prompted {
                clears: &|| during(&ctx),
                waits: &|| (),
            };
            let index = IndexSession::open_for(&ctx, &options(&observer)).unwrap();
            assert!(!index.clearing, "{name}");
            let standing = standing(&ctx.exclusions, &ctx.index_dir).unwrap();
            assert_eq!(standing, Standing::Clear, "{name}");
            let connection = schema::existing(&ctx.index_dir).unwrap().unwrap();
            let pending = schema::pending_drops(&connection).unwrap();
            assert!(pending.is_none(), "{name}");
        }
    }

    /// Somebody who writes during the first hand-over hides the proof until the query clears itself.
    struct Hidden<'a> {
        ctx: &'a Context,
        asked: Cell<u32>,
        writer: RefCell<Option<File>>,
    }

    impl Observer for Hidden<'_> {
        fn observe(&self, event: RefreshEvent) {
            if matches!(event, RefreshEvent::Clearing | RefreshEvent::Waiting) {
                leave_drops(self.ctx);
            }
        }
        fn start_clearing(&self, _: &Context) -> bool {
            self.writer.take();
            self.asked.set(self.asked.get() + 1);
            if self.asked.get() == 1 {
                leave_deleted_row(self.ctx);
                unrecord(&self.ctx.index_dir).unwrap();
            }
            true
        }
    }

    #[test]
    fn a_proof_hidden_during_the_hand_over_is_found_again() {
        for case in ["opening", "publishing", "waiting"] {
            let home = tempfile::tempdir().unwrap();
            let ctx = indexed(home.path());
            drop(IndexSession::open(&ctx).unwrap());
            let observer = Hidden {
                ctx: &ctx,
                asked: Cell::new(0),
                writer: RefCell::new(None),
            };
            let options = options(&observer);
            if case == "opening" {
                leave_drops(&ctx);
            }
            let mut index = IndexSession::open_for(&ctx, &options).unwrap();
            match case {
                "publishing" => leave_drops(&ctx),
                "waiting" => {
                    let path = ctx.index_dir.join(lock::WRITER);
                    observer
                        .writer
                        .replace(lock::exclusive(&path, WAIT).unwrap());
                }
                _ => {}
            }
            let agents = BTreeSet::from([Agent::Claude]);
            index.refresh_gated(&agents, &options).unwrap();
            assert!(index.clearing, "{case}");
            assert_eq!(observer.asked.get(), 2, "{case}");
        }
    }

    /// Hides the proof in every hand-over and brings it back when the query clears.
    struct Hiding<'a> {
        ctx: &'a Context,
        asked: Cell<u32>,
    }

    impl Observer for Hiding<'_> {
        fn observe(&self, event: RefreshEvent) {
            if matches!(event, RefreshEvent::Clearing | RefreshEvent::Waiting) {
                leave_drops(self.ctx);
            }
        }
        fn start_clearing(&self, _: &Context) -> bool {
            self.asked.set(self.asked.get() + 1);
            assert!(self.asked.get() < 500, "asks without an end");
            // FTS5 merges by itself once it has enough deleted rows, and then nothing is left to clear.
            let connection = schema::editable(&self.ctx.index_dir).unwrap().unwrap();
            if !merge_left(&connection).unwrap() {
                leave_deleted_row(self.ctx);
            }
            unrecord(&self.ctx.index_dir).unwrap();
            true
        }
    }

    #[test]
    fn a_query_stops_asking_once_its_time_is_over() {
        let home = tempfile::tempdir().unwrap();
        let ctx = indexed(home.path());
        leave_drops(&ctx);
        let observer = Hiding {
            ctx: &ctx,
            asked: Cell::new(0),
        };
        let resolved = ResolvedStores::resolve(&ctx).unwrap();
        let limits = Limits {
            work: Some(WAIT),
            ..Limits::waiting(WAIT)
        };
        let drops = Drops::HandOver(&observer);
        let done = ensure(
            &ctx,
            &resolved,
            &ctx.index_dir,
            limits,
            Some(&observer),
            drops,
            None,
        );
        assert!(matches!(done, Err(Error::ExclusionsUnfinished)));
        assert!(observer.asked.get() > 0);
    }

    #[test]
    fn a_busy_index_that_nobody_clears_makes_the_query_wait_for_the_writer() {
        let cases: [During<'_>; 2] = [
            ("declined", &|_| false),
            ("proof lost", &|ctx| unrecord(&ctx.index_dir).is_ok()),
        ];
        for (name, during) in cases {
            let home = tempfile::tempdir().unwrap();
            let ctx = indexed(home.path());
            let writer = std::cell::RefCell::new(None);
            let observer = Prompted {
                clears: &|| {
                    let held: Option<File> = writer.take();
                    std::thread::spawn(move || {
                        std::thread::sleep(2 * RETRY);
                        drop(held);
                    });
                    during(&ctx)
                },
                waits: &|| leave_drops(&ctx),
            };
            let options = options(&observer);
            let mut index = IndexSession::open_for(&ctx, &options).unwrap();
            writer.replace(lock::exclusive(&ctx.index_dir.join(lock::WRITER), WAIT).unwrap());
            let refreshed = index
                .refresh_gated(&BTreeSet::from([Agent::Claude]), &options)
                .unwrap();
            assert!(!index.clearing, "{name}");
            assert_eq!(refreshed.rows, crate::index::Rows::Indexed, "{name}");
            let standing = standing(&ctx.exclusions, &ctx.index_dir).unwrap();
            assert_eq!(standing, Standing::Clear, "{name}");
        }
    }

    #[test]
    fn a_query_whose_wait_is_over_answers_beside_drops_only_if_somebody_clears_them() {
        for taken_on in [true, false] {
            let home = tempfile::tempdir().unwrap();
            let ctx = indexed(home.path());
            let observer = Prompted {
                clears: &|| taken_on,
                waits: &|| (),
            };
            let options = RefreshOptions {
                wait: Duration::ZERO,
                ..options(&observer)
            };
            let mut index = IndexSession::open_for(&ctx, &options).unwrap();
            leave_drops(&ctx);
            let _writer = lock::exclusive(&ctx.index_dir.join(lock::WRITER), WAIT).unwrap();
            let agents = BTreeSet::from([Agent::Claude]);
            let refreshed = index.refresh_gated(&agents, &options).unwrap();
            assert_eq!(index.clearing, taken_on);
            let busy = refreshed.status.diagnostics;
            assert_eq!(
                busy.iter().any(|d| d.code == "refresh_in_progress"),
                !taken_on
            );
        }
    }

    #[test]
    fn a_full_refresh_waits_for_a_writer_beside_drops() {
        let home = tempfile::tempdir().unwrap();
        let ctx = indexed(home.path());
        let mut index = IndexSession::open(&ctx).unwrap();
        let writer = lock::exclusive(&ctx.index_dir.join(lock::WRITER), WAIT).unwrap();
        let observer = Prompted {
            clears: &|| panic!("nobody else is asked"),
            waits: &|| leave_drops(&ctx),
        };
        let options = RefreshOptions {
            observer: Some(&observer),
            ..RefreshOptions::FULL
        };
        std::thread::scope(|scope| {
            scope.spawn(move || {
                std::thread::sleep(Duration::from_millis(800));
                drop(writer);
            });
            index
                .refresh(&BTreeSet::from([Agent::Claude]), &options)
                .unwrap();
        });
        assert_eq!(
            standing(&ctx.exclusions, &ctx.index_dir).unwrap(),
            Standing::Clear
        );
    }

    #[test]
    fn a_query_beside_a_clearing_never_asks_for_a_build() {
        let home = tempfile::tempdir().unwrap();
        let ctx = indexed(home.path());
        leave_drops(&ctx);
        let project = home.path().join(".claude/projects/app");
        fs::create_dir_all(&project).unwrap();
        let line = r#"{"type":"user","sessionId":"new","uuid":"u1","cwd":"/app","timestamp":"2026-08-10T10:00:00Z","message":{"role":"user","content":"words"}}"#;
        fs::write(project.join("new.jsonl"), format!("{line}\n")).unwrap();
        let observer = Prompted {
            clears: &|| true,
            waits: &|| (),
        };
        let options = RefreshOptions {
            build: BuildPolicy::Limit {
                max_ms: 0,
                admission: Admission::AllOrNothing,
            },
            ..options(&observer)
        };
        let mut index = IndexSession::open_for(&ctx, &options).unwrap();
        let agents = BTreeSet::from([Agent::Claude]);
        let refreshed = index.refresh_gated(&agents, &options).unwrap();
        assert_eq!(refreshed.status.diagnostics[0].code, "index_required");
        let rows = crate::index::Rows::Live { over_limit: agents };
        assert_eq!(refreshed.rows, rows);
    }

    #[test]
    fn a_query_that_clears_stops_once_only_drops_are_left() {
        // The query is told at the first of these whether it waits for a writer or merges.
        for (event, busy) in [
            (RefreshEvent::Waiting, true),
            (RefreshEvent::Clearing, false),
        ] {
            let home = tempfile::tempdir().unwrap();
            let ctx = indexed(home.path());
            leave_deleted_row(&ctx);
            let _writer = busy.then(|| {
                lock::exclusive(&ctx.index_dir.join(lock::WRITER), WAIT)
                    .unwrap()
                    .unwrap()
            });
            let observer = Proven { ctx: &ctx, event };
            let started = Instant::now();
            let index = IndexSession::open_for(&ctx, &options(&observer)).unwrap();
            assert!(started.elapsed() < Duration::from_secs(5), "{event:?}");
            assert!(index.clearing, "{event:?}");
            let connection = schema::existing(&ctx.index_dir).unwrap().unwrap();
            assert!(merge_left(&connection).unwrap(), "{event:?}");
        }
    }

    #[test]
    fn a_query_that_waits_to_clear_goes_on_once_the_index_is_clear() {
        let home = tempfile::tempdir().unwrap();
        let ctx = indexed(home.path());
        leave_deleted_row(&ctx);
        let _writer = lock::exclusive(&ctx.index_dir.join(lock::WRITER), WAIT).unwrap();
        let observer = Prompted {
            clears: &|| panic!("nothing is left to clear"),
            waits: &|| record(&ctx.index_dir, &ctx.exclusions, seq(&ctx)).unwrap(),
        };
        let started = Instant::now();
        let index = IndexSession::open_for(&ctx, &options(&observer)).unwrap();
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(!index.clearing);
    }

    fn seq(ctx: &Context) -> i64 {
        schema::refresh_seq(&schema::existing(&ctx.index_dir).unwrap().unwrap()).unwrap()
    }

    #[test]
    fn a_query_stops_waiting_for_a_writer_once_only_drops_are_left() {
        let home = tempfile::tempdir().unwrap();
        let ctx = indexed(home.path());
        let observer = Prompted {
            clears: &|| true,
            waits: &|| leave_drops(&ctx),
        };
        let options = options(&observer);
        let mut index = IndexSession::open_for(&ctx, &options).unwrap();
        assert!(!index.clearing);
        let _writer = lock::exclusive(&ctx.index_dir.join(lock::WRITER), WAIT).unwrap();
        let started = Instant::now();
        let refreshed = index
            .refresh_gated(&BTreeSet::from([Agent::Claude]), &options)
            .unwrap();
        assert!(started.elapsed() < options.wait);
        assert!(index.clearing);
        assert!(matches!(refreshed.rows, crate::index::Rows::Live { .. }));
    }

    #[test]
    fn a_session_opened_for_a_full_refresh_clears_drops_itself() {
        let home = tempfile::tempdir().unwrap();
        let ctx = indexed(home.path());
        leave_drops(&ctx);
        let observer = Prompted {
            clears: &|| panic!("nobody else is asked"),
            waits: &|| (),
        };
        let options = RefreshOptions {
            observer: Some(&observer),
            ..RefreshOptions::FULL
        };
        IndexSession::open_for(&ctx, &options).unwrap();
        let standing = standing(&ctx.exclusions, &ctx.index_dir).unwrap();
        assert_eq!(standing, Standing::Clear);
    }

    #[test]
    fn a_public_refresh_clears_drops_itself() {
        let home = tempfile::tempdir().unwrap();
        let ctx = indexed(home.path());
        leave_drops(&ctx);
        let observer = Prompted {
            clears: &|| panic!("nobody else is asked"),
            waits: &|| (),
        };
        let agents = BTreeSet::from([Agent::Claude]);
        crate::refresh(&ctx, &agents, &options(&observer)).unwrap();
        assert_eq!(
            standing(&ctx.exclusions, &ctx.index_dir).unwrap(),
            Standing::Clear
        );
    }

    #[test]
    fn a_row_counts_as_present_only_if_its_file_can_be_seen() {
        let home = tempfile::tempdir().unwrap();
        fs::write(home.path().join("file"), "").unwrap();
        let cases = [
            ("file", true),
            ("file#session=one", true),
            ("gone", false),
            ("gone#session=one", false),
            ("file/below", false),
        ];
        let found = cases.map(|(source, _)| (source, is_visible(home.path(), source)));
        assert_eq!(found, cases);
    }

    type Change = fn(&Connection, &Path, i64);

    #[test]
    fn only_a_complete_proof_of_drops_lets_a_command_answer() {
        const NOTHING: Change = |_, _, _| {};
        let cases: [(&str, Change, &str, Standing); 10] = [
            ("proof", NOTHING, "claude:listed", Standing::OnlyDrops),
            ("new entry", NOTHING, "claude:new", Standing::Unclear),
            (
                "record gone",
                |_, directory, _| unrecord(directory).unwrap(),
                "claude:listed",
                Standing::Unclear,
            ),
            (
                "another record",
                |_, directory, seq| record(directory, &exclusions("claude:other"), seq).unwrap(),
                "claude:listed",
                Standing::Unclear,
            ),
            (
                "refresh by a build that knows no drops",
                |connection, directory, seq| {
                    connection
                        .execute("UPDATE settings SET refresh_seq=refresh_seq+1", [])
                        .unwrap();
                    schema::mark_secure_written(connection, seq + 1).unwrap();
                    record(directory, &Exclusions::default(), seq + 1).unwrap();
                },
                "claude:listed",
                Standing::Unclear,
            ),
            (
                "write by a build that keeps no record",
                |connection, _, seq| {
                    connection
                        .execute("UPDATE settings SET refresh_seq=refresh_seq+1", [])
                        .unwrap();
                    schema::mark_secure_written(connection, seq + 1).unwrap();
                },
                "claude:listed",
                Standing::Unclear,
            ),
            (
                "index of a build that knows no drops",
                |connection, _, _| {
                    connection.execute("DROP TABLE pending_drops", []).unwrap();
                },
                "claude:listed",
                Standing::Unclear,
            ),
            (
                "row for an entry that was dropped, kept under this list",
                |connection, _, _| {
                    connection
                        .execute_batch(
                            "PRAGMA foreign_keys=OFF;
                            INSERT INTO sources SELECT (SELECT namespace FROM meta LIMIT 1),'claude','f.jsonl','listed','[]','','','fresh',0,'[]',1,NULL;
                            INSERT INTO sessions SELECT (SELECT namespace FROM meta LIMIT 1),'claude','listed','f.jsonl','{}';",
                        )
                        .unwrap();
                    let list = crate::index::policy_hash(&exclusions("claude:listed")).unwrap();
                    connection
                        .execute("UPDATE sources SET policy=?1", [list])
                        .unwrap();
                },
                "claude:listed",
                Standing::Unclear,
            ),
            (
                "write without secure_delete",
                |connection, _, _| {
                    connection.execute("DELETE FROM secure_writes", []).unwrap();
                },
                "claude:listed",
                Standing::Unclear,
            ),
            (
                "cleared since",
                |_, directory, seq| record(directory, &exclusions("claude:listed"), seq).unwrap(),
                "claude:listed",
                Standing::Clear,
            ),
        ];
        let outcomes = cases.map(|(name, change, id, _)| {
            let dir = tempfile::tempdir().unwrap();
            let ctx = indexed(dir.path());
            leave_drops(&ctx);
            let connection = schema::editable(&ctx.index_dir).unwrap().unwrap();
            let seq = schema::refresh_seq(&connection).unwrap();
            change(&connection, &ctx.index_dir, seq);
            (name, standing(&exclusions(id), &ctx.index_dir).unwrap())
        });
        assert_eq!(
            outcomes,
            cases.map(|(name, _, _, expected)| (name, expected))
        );
    }

    #[test]
    fn a_process_that_waits_to_merge_leaves_the_index_to_others() {
        for leaves_drops in [false, true] {
            let home = tempfile::tempdir().unwrap();
            let ctx = indexed(home.path());
            let writer = lock::exclusive(&ctx.index_dir.join(lock::WRITER), WAIT).unwrap();
            let (sender, events) = std::sync::mpsc::channel();
            std::thread::scope(|scope| {
                let (ctx, limits) = (&ctx, Limits::waiting(lock::WAIT));
                let waits = scope.spawn(move || {
                    let observer = Events(sender);
                    let lease = lock::Lease::shared(&ctx.index_dir, WAIT).unwrap();
                    Clearing {
                        leaves_drops,
                        ..Clearing::new(ctx, &ctx.index_dir, &lease, limits, Some(&observer))
                    }
                    .run()
                    .map(|_| ())
                });
                assert!(matches!(events.recv().unwrap(), RefreshEvent::Clearing));
                assert!(matches!(events.recv().unwrap(), RefreshEvent::Waiting));
                std::thread::sleep(2 * RETRY);
                assert!(
                    free(&ctx.index_dir, lock::LIFECYCLE, 4 * WAIT),
                    "{leaves_drops}"
                );
                drop(writer);
                waits.join().unwrap().unwrap();
            });
        }
    }

    #[test]
    fn a_refresh_that_waits_for_a_writer_leaves_the_index_to_others() {
        let home = tempfile::tempdir().unwrap();
        let ctx = indexed(home.path());
        drop(IndexSession::open(&ctx).unwrap());
        let writer = lock::exclusive(&ctx.index_dir.join(lock::WRITER), WAIT).unwrap();
        let (sender, events) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let ctx = &ctx;
            let waits = scope.spawn(move || {
                let observer = Events(sender);
                let options = options(&observer);
                let mut index = IndexSession::open_for(ctx, &options).unwrap();
                let agents = BTreeSet::from([Agent::Claude]);
                index.refresh_gated(&agents, &options).unwrap().rows
            });
            assert!(matches!(events.recv().unwrap(), RefreshEvent::Waiting));
            std::thread::sleep(2 * RETRY);
            assert!(free(&ctx.index_dir, lock::LIFECYCLE, 4 * WAIT));
            drop(writer);
            assert_eq!(waits.join().unwrap(), crate::index::Rows::Indexed);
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
        let busy = lock::Lease::shared(&ctx.index_dir, WAIT).unwrap();
        let lease = lock::Lease::shared(&ctx.index_dir, WAIT).unwrap();
        let limits = Limits::waiting(HAND_BACK + Duration::from_secs(30));
        let mut clearing = Clearing::new(&ctx, &ctx.index_dir, &lease, limits, None);
        clearing.lock_writer().unwrap();
        clearing.waiting = Instant::now().checked_sub(HAND_BACK).unwrap();
        std::thread::scope(|scope| {
            let watcher = scope.spawn(|| {
                let handed_back = free(&ctx.index_dir, lock::WRITER, Duration::from_secs(10));
                drop(busy);
                handed_back
            });
            let result = clearing.clear();
            assert!(watcher.join().unwrap());
            result.unwrap();
        });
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
        let done = ensure(
            &ctx,
            &resolved,
            &ctx.index_dir,
            limits,
            None,
            Drops::Clear,
            None,
        );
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
        assert_eq!(
            standing(&ctx.exclusions, &ctx.index_dir).unwrap(),
            Standing::Clear
        );
    }
}
