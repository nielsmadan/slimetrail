mod cache;
pub use cache::{CachedSource, DiscoveryCache, SourceState};
pub mod coverage;
pub mod estimate;
mod exact;
mod hooks;
mod lineage;
mod links;
mod live;
mod lock;
mod multi;
mod postings;
mod refresh;
mod schema;
mod scrub;
#[doc(hidden)]
pub mod search_refresh;
mod store;
mod tail;

pub(crate) use exact::not_found;
pub(crate) use live::Live;
pub use schema::{DATABASE, VERSION};
pub(crate) use scrub::{check as forget_check, forget};
pub use store::Document;
pub(crate) use store::{CandidateTerms, Event, Prefilter};
pub(crate) use tail::tail;

use crate::{
    Admission, Agent, BuildPolicy, Context, Coverage, Diagnostic, Envelope, IndexStats, Observer,
    RefreshEvent, RefreshMode, RefreshOptions, Result, Roots,
    exclude::{self, Matches, MultiMatcher},
    sources::{Inventory, Source},
};
use rusqlite::Connection;
use scrub::{Drops, HandedOver};
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet},
    fs::File,
    sync::Arc,
    time::{Duration, Instant},
};

const STAGING: &str = "staging";
const WRITER_TURN: Duration = Duration::from_millis(250);

/// How a command stopped waiting for its turn to write.
enum Turn {
    Locked(File),
    /// Nobody has to wait for what is left to clear.
    OnlyDrops,
    Busy,
}

impl From<Option<File>> for Turn {
    fn from(lock: Option<File>) -> Self {
        lock.map_or(Self::Busy, Self::Locked)
    }
}

fn limits(mode: RefreshMode) -> scrub::Limits {
    let wait = lock::default_wait();
    match mode {
        RefreshMode::Query => scrub::Limits::query(wait),
        RefreshMode::Full => scrub::Limits::waiting(wait),
    }
}

fn policy_hash(exclusions: &crate::Exclusions) -> Result<String> {
    use sha2::Digest;
    // Slugline also stores the inodes of listed files, which change without the list changing.
    #[derive(serde::Deserialize, serde::Serialize)]
    #[serde(deny_unknown_fields)]
    struct Listed {
        sessions: Vec<serde_json::Value>,
        paths: Vec<serde_json::Value>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        aliases: Vec<serde_json::Value>,
        #[serde(default, rename = "identities", skip_serializing)]
        _identities: serde::de::IgnoredAny,
    }
    let listed: Listed = serde_json::from_slice(&serde_json::to_vec(exclusions)?)?;
    Ok(crate::hex::hex(sha2::Sha256::digest(serde_json::to_vec(
        &listed,
    )?)))
}

struct Writer {
    connection: Connection,
    coverage: Coverage,
    stored: Option<Coverage>,
    pending: Option<Coverage>,
    locked: bool,
    cleared: scrub::Cleared,
    _lock: File,
}

impl Writer {
    fn must_clear(&self, ctx: &Context) -> bool {
        !ctx.exclusions.is_empty() && !self.cleared.known().covers(&ctx.exclusions)
    }
}

impl Writer {
    fn persist_coverage(&self) -> Result<()> {
        if self.stored != Some(self.coverage) {
            schema::set_coverage(&self.connection, self.coverage)?;
        }
        Ok(())
    }
}

pub struct IndexSession {
    connection: Connection,
    namespaces: lock::Namespaces,
    policy: String,
    resolved: crate::roots::ResolvedStores,
    matcher_roots: Vec<Roots>,
    context: Context,
    staging: lock::Staging,
    refreshed: BTreeSet<Agent>,
    stale: BTreeSet<Agent>,
    antigravity_refs: bool,
    hidden: RefCell<Option<lineage::Hidden>>,
    match_cache: RefCell<Option<Arc<exclude::MatchCache>>>,
    match_cache_seq: Cell<Option<i64>>,
    deferred_antigravity: Option<BTreeSet<String>>,
    /// Sources whose rows a refresh would keep under this list, although another one is their stamp.
    keepable: RefCell<BTreeSet<String>>,

    excluded: Cell<bool>,
    matches: RefCell<Matches>,
    lease: lock::Lease,
    keeps_lease: bool,
    limits: scrub::Limits,
    /// What only drops left behind is still being cleared, in another process.
    clearing: bool,
}

pub(crate) struct Refreshed {
    pub(crate) status: Envelope<IndexStats>,
    pub(crate) rows: Rows,
}

/// Where a command finds its answer after a refresh.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Rows {
    Unavailable,
    Indexed,
    /// Nothing was written, so the caller reads what changed from the sources, as a search does, but
    /// not for the agents whose changes exceed the build limit.
    Live {
        over_limit: BTreeSet<Agent>,
    },
}

impl Refreshed {
    const fn indexed(status: Envelope<IndexStats>) -> Self {
        Self {
            status,
            rows: Rows::Indexed,
        }
    }
}

fn inventory(
    reader: &dyn Source,
    ctx: &Context,
    matcher_roots: &[Roots],
    matcher: Option<&MultiMatcher<'_>>,
    lookup: Option<&dyn crate::sources::DiscoveryLookup>,
    key: Option<&crate::SessionKey>,
) -> slugline::Result<Inventory> {
    let mut found = reader.inventory(&ctx.discovery(), lookup, key)?;
    if !ctx.exclusions.is_empty() {
        let local = matcher
            .is_none()
            .then(|| MultiMatcher::new(&ctx.exclusions, matcher_roots, &ctx.cwd));
        if let Some(matcher) = matcher.or(local.as_ref()) {
            found.discovery.sessions.retain(|raw| {
                let entries = matcher.matching(&raw.key, &raw.dependencies);
                if entries.is_empty() {
                    return true;
                }
                found.matches.left_out = true;
                found.matches.entries = std::mem::take(&mut found.matches.entries).union(entries);
                false
            });
        }
    }
    Ok(found)
}

impl IndexSession {
    pub fn open(ctx: &Context) -> Result<Self> {
        Self::open_with_timeout(ctx, lock::default_wait())
    }

    pub fn open_with_timeout(ctx: &Context, timeout: Duration) -> Result<Self> {
        let limits = scrub::Limits::waiting(timeout);
        Self::open_within(ctx, limits, None, Drops::Clear)
    }

    pub(crate) fn open_for(ctx: &Context, refresh: &RefreshOptions<'_>) -> Result<Self> {
        let drops = Drops::of(refresh);
        Self::open_within(ctx, limits(refresh.mode), refresh.observer, drops)
    }

    /// For [`Self::refresh`], which clears drops itself.
    pub(crate) fn open_to_refresh(ctx: &Context, refresh: &RefreshOptions<'_>) -> Result<Self> {
        Self::open_within(ctx, limits(refresh.mode), refresh.observer, Drops::Clear)
    }

    fn open_within(
        ctx: &Context,
        mut limits: scrub::Limits,
        observer: Option<&dyn Observer>,
        mut drops: Drops<'_>,
    ) -> Result<Self> {
        let resolved = crate::roots::ResolvedStores::resolve(ctx)?;
        let namespaces = lock::namespaces(ctx, &resolved)?;
        let policy = policy_hash(&ctx.exclusions)?;
        let directory = lock::validate(ctx, &resolved)?;
        schema::preflight(&directory)?;
        let staging = directory.join(STAGING);
        if std::fs::symlink_metadata(&staging).is_ok() {
            lock::directory(&staging)?;
        }
        let mut context = ctx.clone();
        context.roots = ctx.reader_roots();
        context.index_dir.clone_from(&directory);
        let matcher_roots = resolved.matcher_roots(&context);
        let caller = scrub::CallerScope {
            namespace: &namespaces.context,
            roots: &matcher_roots,
            cwd: &context.cwd,
        };
        let mut matches = Matches::default();
        let (lease, clearing, match_caches) = loop {
            let started = Instant::now();
            let ensured = scrub::ensure(
                ctx,
                &resolved,
                &directory,
                limits,
                observer,
                drops,
                Some(caller),
            )?;
            matches.add_entries(&ensured.matching);
            hooks::reached("ensured");
            let wait = limits.after(started.elapsed()).lock_wait();
            let lease = lock::Lease::acquire(&directory, wait, || {
                schema::prune(&directory)?;
                lock::cleanup(&staging)
            })?;
            limits = limits.after(started.elapsed());
            // Others could write until the lease was taken.
            if !ensured.in_background || scrub::only_drops(&ctx.exclusions, &directory)? {
                break (lease, ensured.in_background, ensured.caches);
            }
            drops = drops.within(limits);
        };
        let owned = lock::Staging::create(&staging)?;
        lock::sweep(&staging, &owned.path)?;
        let connection = schema::read(&directory, &namespaces)?;
        let (match_cache, match_cache_seq) = match_caches
            .and_then(|(seq, caches)| {
                (schema::refresh_seq(&connection).ok() == Some(seq))
                    .then_some(caches)?
                    .into_iter()
                    .find(|cache| {
                        cache.matches_scope(&context.exclusions, &matcher_roots, &context.cwd)
                    })
                    .map(|cache| (Some(cache), Some(seq)))
            })
            .unwrap_or((None, None));

        Ok(Self {
            connection,
            namespaces,
            policy,
            resolved,
            matcher_roots,
            context,

            excluded: Cell::new(false),
            matches: RefCell::new(matches),
            staging: owned,
            refreshed: BTreeSet::new(),
            stale: BTreeSet::new(),
            antigravity_refs: scrub::lists_antigravity(&ctx.exclusions),
            hidden: RefCell::new(None),
            match_cache: RefCell::new(match_cache),
            match_cache_seq: Cell::new(match_cache_seq),
            deferred_antigravity: None,
            keepable: RefCell::new(BTreeSet::new()),
            lease,
            keeps_lease: false,
            limits,
            clearing,
        })
    }

    pub fn namespace(&self) -> &str {
        &self.namespaces.context
    }

    pub fn namespace_for(&self, agent: Agent) -> &str {
        self.namespaces.for_agent(agent)
    }

    pub(crate) fn coverage_rebuilding(&self) -> Result<bool> {
        Ok(schema::coverage(&self.connection)?.is_some_and(|(_, pending)| pending.is_some()))
    }

    pub fn coverage(&self) -> Result<Coverage> {
        Ok(schema::effective_coverage(&self.connection, self.context.coverage)?.coverage)
    }

    pub fn refresh(
        &mut self,
        agents: &BTreeSet<Agent>,
        options: &RefreshOptions<'_>,
    ) -> Result<Envelope<IndexStats>> {
        debug_assert!(!self.clearing);
        let status = self.refresh_with(agents, options, Drops::Clear)?.status;
        Ok(self.noting_exclusions(status))
    }

    pub(crate) const fn left_out(&self) -> bool {
        self.excluded.get()
    }

    fn checks_ancestry(&self, agent: Agent) -> bool {
        agent == Agent::Antigravity && self.antigravity_refs
    }

    /// The matcher that clearing uses for this session's Antigravity rows.
    fn conversation_guards<'a>(
        &self,
        exclusions: &'a crate::Exclusions,
    ) -> Result<BTreeMap<String, MultiMatcher<'a>>> {
        let namespace = self.namespaces.stored(Agent::Antigravity);
        let guard = scrub::guard_for(&namespace.roots_json, exclusions)?;
        Ok(BTreeMap::from([(namespace.id.clone(), guard)]))
    }

    fn note_excluded(&self, excluded: bool) {
        self.excluded.set(self.excluded.get() || excluded);
    }

    fn note_target_discovery(&self, inventory: &Inventory) {
        self.note_excluded(inventory.matches.left_out);
        self.matches.borrow_mut().add(&inventory.matches);
    }

    fn note_discovery(&self, agent: Agent, inventory: &Inventory) {
        self.note_excluded(inventory.matches.left_out);
        let mut matches = self.matches.borrow_mut();
        matches.add(&inventory.matches);
        if !inventory
            .discovery
            .diagnostics
            .iter()
            .any(leaves_sessions_unseen)
        {
            matches.add_store(agent);
        }
    }

    pub(crate) fn noting_exclusions<T>(&self, envelope: Envelope<T>) -> Envelope<T> {
        self.noting(self.excluded.get(), envelope)
    }

    pub(crate) fn noting_unmatched<T>(&self, envelope: Envelope<T>) -> Envelope<T> {
        self.noting(false, envelope)
    }

    fn noting<T>(&self, left_out: bool, mut envelope: Envelope<T>) -> Envelope<T> {
        if !self.context.exclusions.is_empty() {
            let matches = self.matches.borrow();
            let message =
                matches.describe(left_out, &self.context, &self.matcher_roots, &self.resolved);
            envelope.diagnostics.extend(message.map(exclude::note));
        }
        let clearing = self.clearing.then(clearing_in_background);
        envelope.diagnostics.extend(clearing);
        envelope
    }

    pub(crate) fn refresh_gated(
        &mut self,
        agents: &BTreeSet<Agent>,
        options: &RefreshOptions<'_>,
    ) -> Result<Refreshed> {
        self.refresh_with(agents, options, Drops::of(options))
    }

    fn refresh_with(
        &mut self,
        agents: &BTreeSet<Agent>,
        options: &RefreshOptions<'_>,
        drops: Drops<'_>,
    ) -> Result<Refreshed> {
        let readers = multi::registry(&self.context, &self.resolved, agents, &self.staging.path)?;
        self.refresh_from(agents, options, readers, drops)
    }

    fn refresh_from(
        &mut self,
        agents: &BTreeSet<Agent>,
        options: &RefreshOptions<'_>,
        readers: Vec<Box<dyn Source>>,
        drops: Drops<'_>,
    ) -> Result<Refreshed> {
        self.unpin()?;
        // A clearing that timed out may have left the lease unlocked.
        self.take_lease(Instant::now(), Duration::ZERO)?;
        let result = match options.mode {
            RefreshMode::Query => {
                let since = self.current_seq()?;
                self.prepare_since(agents, options, readers, since, drops)
            }
            RefreshMode::Full => refresh::full(self, agents, options, readers),
        };
        self.clear_match_cache();
        result
    }

    #[cfg(any(test, feature = "test-hooks"))]
    pub fn estimate(&self, agents: &BTreeSet<Agent>) -> Result<crate::JobEstimate> {
        let readers = multi::registry(&self.context, &self.resolved, agents, &self.staging.path)?;
        let planned = refresh::plan(self, &self.connection, agents, readers, RefreshMode::Query);
        self.clear_match_cache();
        let planned = planned?;
        let effective = schema::effective_coverage(&self.connection, self.context.coverage)?;
        Ok(crate::JobEstimate {
            agents: planned
                .into_iter()
                .map(|p| p.estimate)
                .filter(|e| e.sessions > 0)
                .collect(),
            coverage: effective.coverage,
            coverage_locked: effective.locked,
        })
    }

    fn current_seq(&mut self) -> Result<i64> {
        self.reopen()?;
        schema::refresh_seq(&self.connection)
    }

    fn prepare_since(
        &mut self,
        agents: &BTreeSet<Agent>,
        options: &RefreshOptions<'_>,
        readers: Vec<Box<dyn Source>>,
        since: i64,
        drops: Drops<'_>,
    ) -> Result<Refreshed> {
        let started = Instant::now();
        if self.clearing {
            return self.answer_live(agents, options, readers, started);
        }
        let writer = match (
            self.wait_for_writer(options.wait, options.observer, drops)?,
            drops,
        ) {
            (Turn::OnlyDrops, Drops::HandOver(observer)) => {
                let drops = self.leave_clearing_to(observer)?;
                self.reopen()?;
                return if self.clearing {
                    self.answer_live(agents, options, readers, started)
                } else {
                    let options = RefreshOptions {
                        wait: options.wait.saturating_sub(started.elapsed()),
                        ..*options
                    };
                    self.prepare_since(agents, &options, readers, since, drops)
                };
            }
            (turn, _) => self.writer_in(turn)?,
        };
        let rebuilding = writer.as_ref().is_some_and(|w| w.pending.is_some());
        let Some(mut writer) = writer.filter(|_| !rebuilding) else {
            self.reopen()?;
            self.pin()?;
            for &agent in agents {
                self.mark_stale(agent);
            }
            let pending = schema::coverage(&self.connection)?.is_some_and(|(_, p)| p.is_some());
            let busy = if rebuilding || pending {
                rebuild_pending()
            } else {
                refresh_in_progress()
            };
            return Ok(Refreshed::indexed(skipped(vec![busy], started)));
        };
        writer.persist_coverage()?;
        // A run published by another process may not have had the same exclusions.
        let published = if self.context.exclusions.is_empty() {
            store::published(&writer.connection, &self.namespaces, agents, since)?
        } else {
            None
        };
        let result = if let Some(diagnostics) = published {
            for &agent in agents {
                self.mark_refreshed(agent);
            }
            Refreshed::indexed(skipped(diagnostics, started))
        } else {
            refresh::write(self, &mut writer, agents, readers, options, Instant::now())?
        };
        self.publish(writer, true, options.observer, drops)?;
        Ok(result)
    }

    /// Leaves the index as it is. Agents whose changes exceed the build limit keep their last state.
    /// Asking for a build would be in vain.
    fn answer_live(
        &mut self,
        agents: &BTreeSet<Agent>,
        options: &RefreshOptions<'_>,
        readers: Vec<Box<dyn Source>>,
        started: Instant,
    ) -> Result<Refreshed> {
        self.pin()?;
        let (over_limit, diagnostics) = if let BuildPolicy::Limit { max_ms, .. } = options.build {
            let coverage = schema::effective_coverage(&self.connection, self.context.coverage)?;
            let connection = &self.connection;
            let planned = refresh::plan(self, connection, agents, readers, options.mode)?;
            let admitted = refresh::admit(
                self,
                connection,
                planned,
                (coverage.coverage, coverage.locked),
                BuildPolicy::Limit {
                    max_ms,
                    admission: Admission::PerAgent,
                },
            )?;
            if admitted.unavailable {
                return Ok(Refreshed {
                    status: skipped(admitted.diagnostics, started),
                    rows: Rows::Unavailable,
                });
            }
            (
                refresh::defer(self, &admitted.over_limit),
                admitted.diagnostics,
            )
        } else {
            Default::default()
        };
        Ok(Refreshed {
            status: skipped(diagnostics, started),
            rows: Rows::Live { over_limit },
        })
    }

    fn only_drops(&self) -> Result<bool> {
        scrub::only_drops(&self.context.exclusions, &self.context.index_dir)
    }

    /// Sets `clearing` if another process takes it on. Returns what to do if drops are left again.
    /// Afterwards the connection is closed.
    fn leave_clearing_to<'a>(&mut self, observer: &'a dyn Observer) -> Result<Drops<'a>> {
        self.clear_match_cache();
        let directory = self.context.index_dir.clone();
        self.connection = Connection::open_in_memory()?;
        let started = Instant::now();
        let handed = scrub::hand_over(
            &self.context,
            &directory,
            &self.lease,
            self.limits,
            observer,
        )?;
        self.limits = self.limits.after(started.elapsed());
        self.staging.restore(&directory.join(STAGING))?;
        self.clearing = matches!(handed, HandedOver::Clearing);
        Ok(match handed {
            HandedOver::Clearing | HandedOver::Hidden => {
                Drops::HandOver(observer).within(self.limits)
            }
            HandedOver::Declined => Drops::Clear,
        })
    }

    /// Lets go of the index while it waits: a process that clears it needs it alone at the end, before
    /// it gives up the writer lock.
    fn wait_for_writer(
        &mut self,
        wait: Duration,
        observer: Option<&dyn Observer>,
        drops: Drops<'_>,
    ) -> Result<Turn> {
        let hands_over = matches!(drops, Drops::HandOver(_));
        let turn = self.take_turn(wait, observer, hands_over)?;
        // The last step of a clearing can have kept the proof out of sight.
        Ok(match turn {
            Turn::Busy if hands_over && self.only_drops()? => Turn::OnlyDrops,
            turn => turn,
        })
    }

    fn take_turn(
        &mut self,
        wait: Duration,
        observer: Option<&dyn Observer>,
        hands_over: bool,
    ) -> Result<Turn> {
        let directory = self.context.index_dir.clone();
        let waiting = || {
            if let Some(observer) = observer {
                observer.observe(RefreshEvent::Waiting);
            }
        };
        if let Some(lock) = lock::writer(&directory, Duration::ZERO, || ())? {
            return Ok(Turn::Locked(lock));
        }
        waiting();
        if wait.is_zero() {
            return Ok(Turn::Busy);
        }
        self.clear_match_cache();
        if self.keeps_lease {
            return lock::writer(&directory, wait, || ()).map(Turn::from);
        }
        let started = Instant::now();
        self.connection = Connection::open_in_memory()?;
        self.lease.release(&directory)?;
        let turn = if hands_over && !self.context.exclusions.is_empty() {
            self.poll_writer(started, wait)
        } else {
            lock::writer(&directory, wait, || ()).map(Turn::from)
        };
        self.take_lease(started, wait)?;
        self.staging.restore(&directory.join(STAGING))?;
        self.reopen()?;
        turn
    }

    /// Expects no lease. Stops early if only drops are left to clear, for which nobody has to wait.
    fn poll_writer(&self, started: Instant, wait: Duration) -> Result<Turn> {
        let directory = &self.context.index_dir;
        loop {
            let left = wait.saturating_sub(started.elapsed());
            let lock = lock::writer(directory, left.min(WRITER_TURN), || ())?;
            if lock.is_some() || left <= WRITER_TURN {
                return Ok(lock.into());
            }
            if self.lease.resume(directory, Duration::ZERO).is_ok() {
                let only_drops = self.only_drops();
                self.lease.release(directory)?;
                if only_drops? {
                    return Ok(Turn::OnlyDrops);
                }
            }
        }
    }

    /// Waits for what is left of `wait`, or of the session's own limits if that is longer. All the time
    /// since `started` counts toward the time limit.
    fn take_lease(&mut self, started: Instant, wait: Duration) -> Result<()> {
        let left = wait.saturating_sub(started.elapsed());
        let limit = self.limits.after(started.elapsed()).lock_wait();
        let taken = self.lease.resume(&self.context.index_dir, left.max(limit));
        self.limits = self.limits.after(started.elapsed());
        taken
    }

    /// Keeps other processes from using the index alone while this session waits for the writer.
    pub(crate) const fn keep_lease(&mut self) {
        self.keeps_lease = true;
    }

    fn writer(
        &mut self,
        wait: Duration,
        observer: Option<&dyn Observer>,
    ) -> Result<Option<Writer>> {
        let turn = self.wait_for_writer(wait, observer, Drops::Clear)?;
        self.writer_in(turn)
    }

    fn writer_in(&self, turn: Turn) -> Result<Option<Writer>> {
        let Turn::Locked(lock) = turn else {
            return Ok(None);
        };
        let connection = schema::open(
            &self.context.index_dir,
            &self.namespaces,
            self.context.coverage,
        )?;
        self.validate_match_cache_on(&connection);
        let effective = schema::effective_coverage(&connection, self.context.coverage)?;
        let cleared = scrub::Cleared::open(&self.context, &connection)?;
        Ok(Some(Writer {
            connection,
            coverage: effective.coverage,
            stored: effective.stored,
            pending: effective.pending,
            locked: effective.locked,
            cleared,
            _lock: lock,
        }))
    }

    pub fn verify_integrity(&self) -> Result<()> {
        let directory = &self.context.index_dir;
        let _lock = lock::writer(directory, RefreshOptions::FULL.wait, || ())?
            .ok_or(crate::Error::IndexBusy)?;
        store::verify_integrity(&schema::open(
            directory,
            &self.namespaces,
            self.context.coverage,
        )?)
    }

    fn mark_refreshing(&mut self, agent: Agent) {
        self.refreshed.remove(&agent);
        if agent == Agent::Antigravity {
            self.deferred_antigravity = None;
        }
    }

    fn mark_refreshed(&mut self, agent: Agent) {
        self.refreshed.insert(agent);
    }

    fn mark_stale(&mut self, agent: Agent) {
        self.mark_refreshing(agent);
        self.stale.insert(agent);
    }

    /// Returns whether it left drops for another process to clear.
    fn clear_again(&mut self, observer: Option<&dyn Observer>, drops: Drops<'_>) -> Result<bool> {
        self.clear_match_cache();
        self.connection = Connection::open_in_memory()?;
        let started = Instant::now();
        let cleared = scrub::again(
            &self.context,
            &self.lease,
            &self.staging,
            self.limits,
            observer,
            drops,
        );
        self.limits = self.limits.after(started.elapsed());
        let restored = self.staging.restore(&self.context.index_dir.join(STAGING));
        let left_drops = cleared?;
        restored?;
        Ok(left_drops)
    }

    fn publish(
        &mut self,
        writer: Writer,
        pin: bool,
        observer: Option<&dyn Observer>,
        drops: Drops<'_>,
    ) -> Result<()> {
        let writer = if writer.must_clear(&self.context) {
            drop(writer);
            let mut drops = drops;
            while !self.clearing && self.clear_again(observer, drops)? {
                let Drops::HandOver(other) = drops else {
                    break;
                };
                drops = self.leave_clearing_to(other)?;
            }
            None
        } else {
            let _ = writer.connection.busy_timeout(Duration::ZERO);
            let _ = writer
                .connection
                .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
            Some(writer)
        };
        self.reopen()?;
        if pin {
            self.pin()?;
        }
        drop(writer);
        Ok(())
    }

    fn reopen(&mut self) -> Result<()> {
        self.connection = schema::read(&self.context.index_dir, &self.namespaces)?;
        self.validate_match_cache();
        Ok(())
    }

    pub(crate) fn pin(&self) -> Result<()> {
        if self.connection.is_autocommit() {
            self.connection.execute_batch("BEGIN")?;
            if let Err(error) =
                self.connection
                    .query_row("SELECT count(*) FROM sqlite_schema", [], |_| Ok(()))
            {
                let _ = self.connection.execute_batch("ROLLBACK");
                self.clear_match_cache();
                return Err(error.into());
            }
            self.validate_match_cache();
        }
        Ok(())
    }

    fn validate_match_cache(&self) {
        self.validate_match_cache_on(&self.connection);
    }

    fn validate_match_cache_on(&self, connection: &Connection) {
        if self
            .match_cache_seq
            .get()
            .is_none_or(|seq| schema::refresh_seq(connection).ok() != Some(seq))
        {
            self.clear_match_cache();
        }
    }

    pub(super) fn clear_match_cache(&self) {
        self.match_cache_seq.set(None);
        self.match_cache.borrow_mut().take();
    }

    fn unpin(&self) -> Result<()> {
        if !self.connection.is_autocommit() {
            self.connection.execute_batch("ROLLBACK")?;
            self.hidden.take();
            self.clear_match_cache();
        }
        Ok(())
    }
}

fn leaves_sessions_unseen(diagnostic: &Diagnostic) -> bool {
    matches!(
        diagnostic.code.as_str(),
        "migration_pending" | "unsupported_legacy_store"
    ) || diagnostic.code.ends_with("_unavailable")
}

pub(crate) const REFRESH_IN_PROGRESS: &str = "refresh_in_progress";
pub(crate) const COVERAGE_REBUILD_PENDING: &str = "coverage_rebuild_pending";

fn refresh_in_progress() -> Diagnostic {
    Diagnostic {
        agent: None,
        source: None,
        code: REFRESH_IN_PROGRESS.into(),
        message: "Another slimetrail process is refreshing the index; results come from the last published index".into(),
    }
}

fn clearing_in_background() -> Diagnostic {
    Diagnostic {
        agent: None,
        source: None,
        code: "index_clearing".into(),
        message: "Text of deleted sessions is still being cleared from the index in the background; it is not part of this answer. `slimetrail forget --check` with the same exclusion list tells when it is gone".into(),
    }
}

fn rebuild_pending() -> Diagnostic {
    Diagnostic {
        agent: None,
        source: None,
        code: COVERAGE_REBUILD_PENDING.into(),
        message: "A search coverage rebuild is unfinished; search results may be missing matches until `slimetrail index` completes it".into(),
    }
}

fn skipped(diagnostics: Vec<Diagnostic>, started: Instant) -> Envelope<IndexStats> {
    Envelope {
        version: 1,
        incomplete: !diagnostics.is_empty(),
        diagnostics,
        data: Some(IndexStats {
            discovered: 0,
            reused: 0,
            reparsed: 0,
            removed: 0,
            failed: 0,
            elapsed_ms: started.elapsed().as_millis().try_into().unwrap_or(u64::MAX),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        DiscoveryCache, Progress, sources,
        testing::{context, devin_store},
    };
    use std::{fs, os::unix::fs::PermissionsExt, path::Path};

    fn devin_fixture(base: &Path) -> (Context, Connection) {
        let ctx = context(base);
        let db = devin_store(&ctx);
        db.execute_batch("INSERT INTO sessions VALUES('one','/fixture','Title',1,2,NULL,0);")
            .unwrap();
        (ctx, db)
    }

    #[test]
    fn indexed_database_discovery_uses_owned_staging_and_private_files() {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, _db) = devin_fixture(dir.path());
        let index = IndexSession::open(&ctx).unwrap();
        let reader = sources::registry_in(&index.context.discovery(), &index.staging.path)
            .into_iter()
            .find(|s| s.agent() == Agent::Devin)
            .unwrap();
        let discovery = reader
            .discover_with(&index.context.discovery(), Some(&DiscoveryCache::default()))
            .unwrap();
        let snapshot = discovery.sessions[0].snapshot.as_ref().unwrap();
        assert_eq!(
            snapshot.directory.path().parent(),
            Some(index.staging.path.as_path())
        );
        for entry in fs::read_dir(snapshot.directory.path()).unwrap() {
            assert_eq!(
                entry.unwrap().metadata().unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let path = snapshot.database.clone();
        let mut other = ctx;
        other.index_dir = dir.path().join("other-index");
        drop(IndexSession::open(&other).unwrap());
        assert!(path.exists());
        drop(discovery);
        assert!(!path.exists());
        assert_eq!(
            fs::read_dir(&index.staging.path)
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect::<Vec<_>>(),
            ["owner.lock"]
        );
    }

    #[test]
    fn repeated_query_refreshes_see_changes_and_pin_a_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, db) = devin_fixture(dir.path());
        let agents = BTreeSet::from([Agent::Devin]);
        let mut index = IndexSession::open(&ctx).unwrap();
        let first = index.refresh(&agents, &RefreshOptions::QUERY).unwrap();
        assert_eq!(first.data.unwrap().discovered, 1);
        assert!(!index.connection.is_autocommit());
        db.execute_batch("INSERT INTO sessions VALUES('two','/fixture','Other',3,4,NULL,0);")
            .unwrap();
        let second = index.refresh(&agents, &RefreshOptions::QUERY).unwrap();
        assert_eq!(second.data.unwrap().discovered, 2);
        assert!(!index.connection.is_autocommit());
    }

    #[test]
    fn standing_clear_cache_is_reused_and_cleared_on_refresh_and_unpin() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let (ctx, _) = devin_fixture(&root);
        let list = br#"{"version": 1, "sessions": ["claude:hidden"], "paths": []}"#;
        let ctx = ctx.with_exclusions(crate::Exclusions::parse(list).unwrap());
        let agents = BTreeSet::from([Agent::Devin]);
        let mut initial = IndexSession::open(&ctx).unwrap();
        assert!(initial.match_cache.borrow().is_none());
        initial.refresh(&agents, &RefreshOptions::QUERY).unwrap();
        assert!(initial.match_cache.borrow().is_none());
        drop(initial);

        let mut reopened = IndexSession::open(&ctx).unwrap();
        assert!(reopened.match_cache.borrow().is_some());
        assert!(reopened.unpinned_matcher().is_some());
        reopened.refresh(&agents, &RefreshOptions::QUERY).unwrap();
        assert!(reopened.match_cache.borrow().is_none());
        assert!(reopened.matcher().unwrap().is_some());
        assert!(reopened.match_cache.borrow().is_some());
        reopened.unpin().unwrap();
        assert!(reopened.match_cache.borrow().is_none());
    }

    #[test]
    fn standing_clear_cache_handoff_hits_for_symlinked_root_and_rejects_flip() {
        let dir = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(dir.path()).unwrap();
        let real_home = base.join("real-home");
        let other_home = base.join("other-home");
        let link_home = base.join("link-home");
        let index_dir = base.join("index");
        fs::create_dir_all(&real_home).unwrap();
        fs::create_dir_all(&other_home).unwrap();
        std::os::unix::fs::symlink(&real_home, &link_home).unwrap();

        let _ = devin_fixture(&real_home);
        let ctx = crate::testing::context_at(&link_home)
            .index_dir(index_dir)
            .build()
            .with_exclusions(
                crate::Exclusions::parse(
                    br#"{"version": 1, "sessions": ["claude:hidden"], "paths": []}"#,
                )
                .unwrap(),
            );
        let agents = BTreeSet::from([Agent::Devin]);
        let mut initial = IndexSession::open(&ctx).unwrap();
        initial.refresh(&agents, &RefreshOptions::QUERY).unwrap();
        drop(initial);

        let reopened = IndexSession::open(&ctx).unwrap();
        let handed_off = reopened
            .match_cache
            .borrow()
            .clone()
            .expect("Standing::Clear cache should hand off across symlinked root");
        assert!(reopened.unpinned_matcher().unwrap().cache().is_some());
        let same = reopened.match_cache.borrow().clone().unwrap();
        assert!(Arc::ptr_eq(&handed_off, &same));

        fs::remove_file(&link_home).unwrap();
        std::os::unix::fs::symlink(&other_home, &link_home).unwrap();
        assert!(reopened.unpinned_matcher().unwrap().cache().is_some());
        let replaced = reopened.match_cache.borrow().clone().unwrap();
        assert!(!Arc::ptr_eq(&handed_off, &replaced));
        drop(reopened);

        let after_flip_open = IndexSession::open(&ctx).unwrap();
        assert!(after_flip_open.match_cache.borrow().is_none());
    }

    #[test]
    fn query_reuses_runs_published_by_a_refresh_that_started_after_it() {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, db) = devin_fixture(dir.path());
        let agents = BTreeSet::from([Agent::Devin]);
        let mut waiting = IndexSession::open(&ctx).unwrap();
        waiting.refresh(&agents, &RefreshOptions::QUERY).unwrap();
        db.execute_batch("INSERT INTO sessions VALUES('two','/fixture','Other',3,4,NULL,0);")
            .unwrap();
        let since = waiting.current_seq().unwrap();
        let mut other = IndexSession::open(&ctx).unwrap();
        assert_eq!(
            other
                .refresh(&agents, &RefreshOptions::QUERY)
                .unwrap()
                .data
                .unwrap()
                .discovered,
            2
        );
        let readers = sources::registry_in(&waiting.context.discovery(), &waiting.staging.path);
        let coalesced = waiting
            .prepare_since(
                &agents,
                &RefreshOptions::QUERY,
                readers,
                since,
                Drops::Clear,
            )
            .unwrap()
            .status;
        assert!(!coalesced.incomplete, "{:?}", coalesced.diagnostics);
        assert_eq!(coalesced.data.unwrap().discovered, 0);
        let two = crate::SessionKey {
            agent: Agent::Devin,
            id: "two".into(),
        };
        assert_eq!(waiting.session(&two).unwrap().unwrap().key, two);
    }

    #[test]
    fn a_query_with_a_list_does_not_reuse_a_run_that_may_have_had_another() {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, _db) = devin_fixture(dir.path());
        let list = br#"{"version": 1, "sessions": ["devin:other"], "paths": []}"#;
        let ctx = ctx.with_exclusions(crate::Exclusions::parse(list).unwrap());
        let agents = BTreeSet::from([Agent::Devin]);
        let mut waiting = IndexSession::open(&ctx).unwrap();
        waiting.refresh(&agents, &RefreshOptions::QUERY).unwrap();
        let since = waiting.current_seq().unwrap();
        let unlisted = ctx.with_exclusions(crate::Exclusions::default());
        let mut other = IndexSession::open(&unlisted).unwrap();
        other.refresh(&agents, &RefreshOptions::QUERY).unwrap();
        let readers = sources::registry_in(&waiting.context.discovery(), &waiting.staging.path);
        let refreshed = waiting
            .prepare_since(
                &agents,
                &RefreshOptions::QUERY,
                readers,
                since,
                Drops::Clear,
            )
            .unwrap()
            .status;
        assert_eq!(refreshed.data.unwrap().discovered, 1);
    }

    #[derive(Default)]
    struct Recorder(std::cell::RefCell<Vec<RefreshEvent>>);

    impl Observer for Recorder {
        fn observe(&self, event: RefreshEvent) {
            self.0.borrow_mut().push(event);
        }
    }

    #[test]
    fn observer_hears_progress_for_each_session_and_a_busy_writer() {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, _db) = devin_fixture(dir.path());
        let agents = BTreeSet::from([Agent::Devin]);
        let recorder = Recorder::default();
        let observed = RefreshOptions {
            observer: Some(&recorder),
            ..RefreshOptions::QUERY
        };
        let mut index = IndexSession::open(&ctx).unwrap();
        index.refresh(&agents, &observed).unwrap();
        let events = recorder.0.take();
        let [
            RefreshEvent::Started(start),
            RefreshEvent::Advanced(step),
            RefreshEvent::Finished(end),
        ] = events[..]
        else {
            panic!("unexpected events {events:?}");
        };
        assert_eq!(
            (start.sessions, start.total_sessions, start.bytes),
            (0, 1, 0)
        );
        assert!(start.total_bytes > 0);
        let done = Progress {
            sessions: 1,
            bytes: start.total_bytes,
            ..start
        };
        assert_eq!((step, end), (done, done));
        let lock = File::options()
            .read(true)
            .write(true)
            .open(ctx.index_dir.join("writer.lock"))
            .unwrap();
        lock.try_lock().unwrap();
        let immediate = RefreshOptions {
            wait: Duration::ZERO,
            ..observed
        };
        index.refresh(&agents, &immediate).unwrap();
        assert_eq!(recorder.0.take(), [RefreshEvent::Waiting]);
    }

    #[derive(Default)]
    struct Timed(std::cell::RefCell<Vec<(Instant, RefreshEvent)>>);

    impl Observer for Timed {
        fn observe(&self, event: RefreshEvent) {
            self.0.borrow_mut().push((Instant::now(), event));
        }
    }

    #[test]
    fn coverage_rebuild_reports_progress_and_counts_toward_the_refresh_time() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        let path = ctx.roots.claude_projects.join("project/many.jsonl");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let lines: String = (0..25_000)
            .map(|i| {
                serde_json::json!({"type":"user","sessionId":"many","message":format!("message {i}")})
                    .to_string()
                    + "\n"
            })
            .collect();
        fs::write(&path, lines).unwrap();
        let agents = BTreeSet::from([Agent::Claude]);
        IndexSession::open(&ctx)
            .unwrap()
            .refresh(&agents, &RefreshOptions::QUERY)
            .unwrap();
        let full = ctx.with_coverage(Coverage::Full, false);
        let timed = Timed::default();
        let observed = RefreshOptions {
            observer: Some(&timed),
            ..RefreshOptions::FULL
        };
        let mut index = IndexSession::open(&full).unwrap();
        let result = index.refresh(&agents, &observed).unwrap();
        let events = timed.0.take();
        let rebuilt: Vec<_> = events
            .iter()
            .filter_map(|(_, event)| match event {
                RefreshEvent::Rebuilding(rebuild) => Some((rebuild.entries, rebuild.total_entries)),
                _ => None,
            })
            .collect();
        assert_eq!(
            rebuilt,
            [
                (0, 25_000),
                (10_000, 25_000),
                (20_000, 25_000),
                (25_000, 25_000)
            ]
        );
        let started = events
            .iter()
            .find(|(_, event)| matches!(event, RefreshEvent::Started(_)))
            .unwrap()
            .0;
        let rebuild_ms = started.duration_since(events[0].0).as_millis();
        assert!(rebuild_ms > 0);
        let stats = result.data.unwrap();
        assert_eq!(stats.reused, 1);
        assert!(
            u128::from(stats.elapsed_ms) >= rebuild_ms,
            "{stats:?} {rebuild_ms}"
        );
        fs::remove_file(&path).unwrap();
        let removed = index.refresh(&agents, &RefreshOptions::QUERY).unwrap();
        assert_eq!(removed.data.unwrap().removed, 1);
        index.verify_integrity().unwrap();
        let fts: i64 = Connection::open(full.index_dir.join(DATABASE))
            .unwrap()
            .query_row("SELECT count(*) FROM search_fts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(fts, 0);
    }

    #[test]
    fn busy_writer_during_a_coverage_rebuild_reports_the_pending_rebuild() {
        let dir = tempfile::tempdir().unwrap();
        let (ctx, _db) = devin_fixture(dir.path());
        let agents = BTreeSet::from([Agent::Devin]);
        let mut index = IndexSession::open(&ctx).unwrap();
        index.refresh(&agents, &RefreshOptions::QUERY).unwrap();
        Connection::open(ctx.index_dir.join(DATABASE))
            .unwrap()
            .execute("UPDATE settings SET coverage_pending='full'", [])
            .unwrap();
        let lock = File::options()
            .read(true)
            .write(true)
            .open(ctx.index_dir.join("writer.lock"))
            .unwrap();
        lock.try_lock().unwrap();
        let immediate = RefreshOptions {
            wait: Duration::ZERO,
            ..RefreshOptions::QUERY
        };
        let result = index.refresh(&agents, &immediate).unwrap();
        assert!(result.incomplete);
        assert_eq!(
            result
                .diagnostics
                .iter()
                .map(|d| d.code.as_str())
                .collect::<Vec<_>>(),
            ["coverage_rebuild_pending"]
        );
    }
}

#[cfg(test)]
mod guarded_tests {
    use super::*;
    use crate::{
        Agent, Discovery, Entry, Fingerprint, ParsedSession, RawSession, SessionKey,
        sources::{DiscoveryLookup, ParseObserver, ParseOptions, Source},
    };
    use crate::{Exclusions, testing::context};
    use std::path::Path;
    use std::path::PathBuf;

    struct Events(std::sync::mpsc::Sender<RefreshEvent>);

    impl Observer for Events {
        fn observe(&self, event: RefreshEvent) {
            let _ = self.0.send(event);
        }
    }

    fn alone(ctx: &Context) -> bool {
        lock::exclusive(&ctx.index_dir.join(lock::LIFECYCLE), Duration::ZERO)
            .unwrap()
            .is_some()
    }

    #[test]
    fn a_session_that_waits_for_the_writer_leaves_the_index_to_others() {
        let home = tempfile::tempdir().unwrap();
        let ctx = context(home.path());
        let agents = BTreeSet::from([Agent::Claude]);
        crate::refresh(&ctx, &agents, &RefreshOptions::FULL).unwrap();
        let writer = lock::exclusive(&ctx.index_dir.join(lock::WRITER), lock::WAIT).unwrap();
        let (sender, events) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let (ctx, agents) = (&ctx, &agents);
            let waits = scope.spawn(move || {
                let observer = Events(sender);
                let options = RefreshOptions {
                    observer: Some(&observer),
                    ..RefreshOptions::FULL
                };
                crate::refresh(ctx, agents, &options).map(|_| ())
            });
            while !matches!(events.recv().unwrap(), RefreshEvent::Waiting) {}
            let started = Instant::now();
            while !alone(ctx) {
                assert!(started.elapsed() < lock::WAIT);
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(!waits.is_finished());
            drop(writer);
            waits.join().unwrap().unwrap();
        });
    }

    /// Runs a query of `index` that cannot get the writer lock in time, and `other` while it waits.
    fn refused(index: &mut IndexSession, other: impl Fn(&Context) + Sync) {
        let ctx = index.context.clone();
        let writer = lock::exclusive(&ctx.index_dir.join(lock::WRITER), lock::WAIT).unwrap();
        std::thread::scope(|scope| {
            let (sender, events) = std::sync::mpsc::channel();
            let (ctx, other) = (&ctx, &other);
            scope.spawn(move || {
                while !matches!(events.recv().unwrap(), RefreshEvent::Waiting) {}
                other(ctx);
                // Until the query ends.
                let _ = events.recv();
                drop(writer);
            });
            let observer = Events(sender);
            let options = RefreshOptions {
                observer: Some(&observer),
                wait: Duration::from_secs(1),
                ..RefreshOptions::QUERY
            };
            index
                .refresh(&BTreeSet::from([Agent::Claude]), &options)
                .unwrap();
        });
    }

    #[test]
    fn a_session_works_on_after_another_process_cleared_the_index_meanwhile() {
        let home = tempfile::tempdir().unwrap();
        let ctx = context(home.path());
        let mut index = IndexSession::open(&ctx).unwrap();
        refused(&mut index, |ctx| {
            let path = ctx.index_dir.join(lock::LIFECYCLE);
            let _alone = lock::exclusive(&path, lock::WAIT).unwrap().unwrap();
            lock::clear(&ctx.index_dir.join(STAGING), None).unwrap();
        });
        assert!(index.staging.path.is_dir());
        assert!(!alone(&ctx));
        schema::refresh_seq(&index.connection).unwrap();
    }

    #[test]
    fn both_waits_of_a_query_count_toward_its_time_limit() {
        let home = tempfile::tempdir().unwrap();
        let ctx = context(home.path());
        let mut index = IndexSession::open(&ctx).unwrap();
        index.limits = scrub::Limits {
            wait: lock::WAIT,
            work: Some(lock::WAIT),
        };
        let busy = Duration::from_millis(1500);
        refused(&mut index, |ctx| {
            let path = ctx.index_dir.join(lock::LIFECYCLE);
            let _alone = lock::exclusive(&path, lock::WAIT).unwrap().unwrap();
            std::thread::sleep(busy);
        });
        assert!(index.limits.work.unwrap() <= lock::WAIT.saturating_sub(busy));
    }

    #[test]
    fn a_full_refresh_waits_for_the_index_as_long_as_for_the_writer() {
        let home = tempfile::tempdir().unwrap();
        let ctx = context(home.path());
        let mut index = IndexSession::open(&ctx).unwrap();
        index.limits = scrub::Limits::waiting(Duration::ZERO);
        let writer = lock::exclusive(&ctx.index_dir.join(lock::WRITER), lock::WAIT).unwrap();
        std::thread::scope(|scope| {
            let (sender, events) = std::sync::mpsc::channel();
            let ctx = &ctx;
            scope.spawn(move || {
                while !matches!(events.recv().unwrap(), RefreshEvent::Waiting) {}
                let path = ctx.index_dir.join(lock::LIFECYCLE);
                let _alone = lock::exclusive(&path, lock::WAIT).unwrap().unwrap();
                drop(writer);
                std::thread::sleep(Duration::from_millis(500));
            });
            let observer = Events(sender);
            let options = RefreshOptions {
                observer: Some(&observer),
                ..RefreshOptions::FULL
            };
            index
                .refresh(&BTreeSet::from([Agent::Claude]), &options)
                .unwrap();
        });
    }

    #[test]
    fn a_worker_keeps_the_index_while_it_waits_for_the_writer() {
        let home = tempfile::tempdir().unwrap();
        let ctx = context(home.path());
        let mut index = IndexSession::open(&ctx).unwrap();
        index.keep_lease();
        refused(&mut index, |ctx| {
            let path = ctx.index_dir.join(lock::LIFECYCLE);
            let wait = Duration::from_millis(300);
            assert!(lock::exclusive(&path, wait).unwrap().is_none());
        });
    }

    #[test]
    fn a_refresh_takes_back_a_lease_that_was_lost() {
        let home = tempfile::tempdir().unwrap();
        let ctx = context(home.path());
        let mut index = IndexSession::open(&ctx).unwrap();
        index.lease.release(&ctx.index_dir).unwrap();
        index
            .refresh(&BTreeSet::from([Agent::Claude]), &RefreshOptions::FULL)
            .unwrap();
        assert!(!alone(&ctx));
    }

    struct Forgetful;

    impl Source for Forgetful {
        fn agent(&self) -> Agent {
            Agent::Pi
        }

        fn discover_with(
            &self,
            _: &slugline::DiscoveryContext,
            _: Option<&dyn DiscoveryLookup>,
        ) -> slugline::Result<Discovery> {
            let sessions = [
                ("listed", "/fixture/a"),
                ("companion", "/fixture/b"),
                ("open", "/fixture/c"),
            ]
            .map(|(id, dependency)| RawSession {
                key: SessionKey {
                    agent: Agent::Pi,
                    id: id.into(),
                },
                source: id.into(),
                dependencies: vec![PathBuf::from(dependency)],
                fingerprint: Fingerprint {
                    signature: String::new(),
                    title_mark: None,
                },
                snapshot: None,
            });
            Ok(Discovery {
                sessions: sessions.into(),
                ..Discovery::default()
            })
        }

        fn inventory(
            &self,
            ctx: &slugline::DiscoveryContext,
            lookup: Option<&dyn DiscoveryLookup>,
            _: Option<&SessionKey>,
        ) -> slugline::Result<Inventory> {
            Ok(Inventory {
                discovery: self.discover_with(ctx, lookup)?,
                ..Inventory::default()
            })
        }
        fn parse(
            &self,
            _: &RawSession,
            _: &ParseOptions,
            _: Option<&mut dyn ParseObserver>,
            _: &mut dyn FnMut(Entry) -> slugline::Result<()>,
        ) -> slugline::Result<ParsedSession> {
            unreachable!()
        }
    }

    #[test]
    fn excluded_sessions_a_reader_still_finds_are_dropped() {
        let ctx = context(Path::new("/fixture/home"));
        let list = br#"{"version": 1, "sessions": ["pi:listed"], "paths": ["/fixture/b"]}"#;
        let ctx = ctx.with_exclusions(Exclusions::parse(list).unwrap());
        let key = SessionKey {
            agent: Agent::Pi,
            id: "open".into(),
        };
        let roots = [ctx.reader_roots()];
        for found in [
            inventory(&Forgetful, &ctx, &roots, None, None, None).unwrap(),
            inventory(&Forgetful, &ctx, &roots, None, None, Some(&key)).unwrap(),
        ] {
            assert!(found.matches.left_out);
            let kept: Vec<_> = found
                .discovery
                .sessions
                .into_iter()
                .map(|raw| raw.key)
                .collect();
            assert_eq!(kept, std::slice::from_ref(&key));
        }
    }
}
