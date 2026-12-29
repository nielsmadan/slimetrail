use super::{STAGING, lock, postings, schema, search_refresh, store};
use crate::{
    Agent, Context, Diagnostic, Error, Exclusions, ForgetCheck, ForgetCheckReason, ForgetOptions,
    ForgetStats, Observer, RefreshEvent, Result, Roots, SessionKey,
    exclude::{Matches, MultiMatcher},
    roots::{AgentRoots, ResolvedStores},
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
const RETRY: Duration = Duration::from_millis(250);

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

fn path_present(path: &Path) -> bool {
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

fn can_clean_in_place(
    exclusions: &Exclusions,
    cwd: &Path,
    matcher_roots: &[Roots],
    dropped: &[store::DroppedRow],
    any_source_exists: bool,
    remaining: &Exclusions,
) -> Result<bool> {
    if any_source_exists {
        return Ok(false);
    }
    let non_paths = strip_for_drop(exclusions, &BTreeSet::new())?;
    if !remaining.covers(&non_paths) {
        return Ok(false);
    }
    let guard = MultiMatcher::new(exclusions, matcher_roots, cwd);
    Ok(dropped
        .iter()
        .all(|row| guard.matching(&row.key, &row.dependencies).is_empty()))
}

/// Keeps the record true while a writer adds sessions.
pub(super) struct Cleared {
    directory: PathBuf,
    known: Exclusions,
    seq: i64,
    in_place_ok: bool,
}

impl Cleared {
    pub(super) fn open(ctx: &Context, connection: &Connection) -> Result<Self> {
        let directory = ctx.index_dir.clone();
        let seq = schema::refresh_seq(connection)?;
        let known = recorded(&directory, seq)?;
        if known.is_empty() {
            unrecord(&directory)?;
        }
        let in_place_ok = !ctx.exclusions.is_empty() && known.covers(&ctx.exclusions);
        Ok(Self {
            directory,
            known,
            seq,
            in_place_ok,
        })
    }

    pub(super) const fn in_place_seq(&self) -> Option<i64> {
        if self.in_place_ok {
            Some(self.seq)
        } else {
            None
        }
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
        if self.known.is_empty() {
            return Ok(());
        }
        let matching = match matcher {
            Some(matcher) => matcher.matching(key, dependencies),
            None => {
                MultiMatcher::new(&self.known, matcher_roots, &ctx.cwd).matching(key, dependencies)
            }
        };
        if matching.is_empty() {
            return Ok(());
        }
        *matcher = None;
        let updated = self.known.without(&matching);
        if self.in_place_ok && !updated.covers(&ctx.exclusions) {
            self.in_place_ok = false;
        }
        self.keep(&updated)
    }

    pub(super) fn admit_parent(
        &mut self,
        ctx: &Context,
        matcher_roots: &[Roots],
        matcher: &mut Option<MultiMatcher<'_>>,
        parent: &SessionKey,
    ) -> Result<()> {
        if parent.agent == Agent::Antigravity {
            self.admit(ctx, matcher_roots, matcher, parent, &[])?;
        }
        Ok(())
    }

    #[must_use = "caller must schedule a scrub when this returns true"]
    pub(super) fn record_drops(
        &mut self,
        ctx: &Context,
        matcher_roots: &[Roots],
        matcher: Option<&mut Option<MultiMatcher<'_>>>,
        dropped: &[store::DroppedRow],
        seen: &BTreeSet<String>,
    ) -> Result<bool> {
        if dropped.is_empty() {
            return Ok(false);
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
        let needs_scrub = !ctx.exclusions.is_empty() && !self.known.covers(&ctx.exclusions);
        if needs_scrub && self.in_place_ok {
            self.in_place_ok = can_clean_in_place(
                &ctx.exclusions,
                &ctx.cwd,
                matcher_roots,
                dropped,
                any_source_exists,
                &self.known,
            )?;
        }
        Ok(needs_scrub)
    }

    fn keep(&mut self, exclusions: &Exclusions) -> Result<()> {
        self.known.clone_from(exclusions);
        self.record()
    }

    fn record(&self) -> Result<()> {
        record(&self.directory, &self.known, self.seq)
    }
}

pub(super) fn ensure(
    ctx: &Context,
    resolved: &ResolvedStores,
    directory: &Path,
    timeout: Duration,
    observer: Option<&dyn Observer>,
) -> Result<Matches> {
    let mut cleared = Matches::default();
    if ctx.exclusions.is_empty() {
        return Ok(cleared);
    }
    sweep_scratch(ctx, resolved)?;
    let started = Instant::now();
    loop {
        let left = timeout.saturating_sub(started.elapsed());
        {
            let _lease = lock::Lease::shared(directory, left).map_err(|error| match error {
                Error::IndexBusy => Error::ExclusionsBusy,
                other => other,
            })?;
            if clean(&ctx.exclusions, directory)? {
                return Ok(cleared);
            }
        }
        let left = timeout.saturating_sub(started.elapsed());
        if let Some(_alone) = lock::alone(directory, left.min(RETRY))? {
            let (_, matching) = scrub(ctx, directory, None, Rewrite::FullIfNeeded, observer)?;
            cleared.add_entries(&matching);
            return Ok(cleared);
        }
        if started.elapsed() >= timeout {
            return Err(Error::ExclusionsBusy);
        }
    }
}

/// Clears the index again for a session that holds `lease` and has no open connection.
pub(super) fn again(
    ctx: &Context,
    lease: &lock::Lease,
    staging: &lock::Staging,
    timeout: Duration,
    observer: Option<&dyn Observer>,
    in_place_seq: Option<i64>,
) -> Result<()> {
    let directory = &ctx.index_dir;
    let mode = in_place_seq.map_or(Rewrite::FullIfNeeded, Rewrite::InPlaceIfPossible);
    lease
        .alone(directory, timeout, || {
            let own = Some(staging.path.as_path());
            scrub(ctx, directory, own, mode, observer)
        })?
        .map(|_| ())
        .ok_or(Error::ExclusionsBusy)
}

pub(super) fn ensure_existing(
    ctx: &Context,
    resolved: &ResolvedStores,
    timeout: Duration,
) -> Result<()> {
    if ctx.exclusions.is_empty() {
        return Ok(());
    }
    if !exists(&ctx.cwd.join(&ctx.index_dir))? {
        return sweep_scratch(ctx, resolved);
    }
    let directory = lock::validate(ctx, resolved)?;
    ensure(ctx, resolved, &directory, timeout, None)?;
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
    let _alone = lock::alone(&directory, *wait)?.ok_or(Error::ExclusionsBusy)?;
    scrub(ctx, &directory, None, Rewrite::Always, *observer).map(|(stats, _)| stats)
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
    Ok(listed(&connection, exclusions, &guards)?.rows.is_empty())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Rewrite {
    Always,
    FullIfNeeded,
    InPlaceIfPossible(i64),
}

/// The caller must be the only process using the index.
fn scrub(
    ctx: &Context,
    directory: &Path,
    own_staging: Option<&Path>,
    rewrite: Rewrite,
    observer: Option<&dyn Observer>,
) -> Result<(ForgetStats, Exclusions)> {
    schema::preflight(directory)?;
    let staging = directory.join(STAGING);
    lock::clear(&staging, own_staging)?;
    search_refresh::restrict(directory, &ctx.exclusions)?;
    let indexes_removed = remove_other_indexes(directory)?;
    let Some(connection) = schema::editable(directory)? else {
        let abandoned = schema::leftover(directory)?;
        schema::remove_database(directory)?;
        sync(directory)?;
        record(directory, &ctx.exclusions, 0)?;
        let stats = ForgetStats {
            removed: 0,
            indexes_removed: indexes_removed + u64::from(abandoned),
            unmatched: ctx.exclusions.entries(),
            unrecognized_files: unrecognized(directory)?,
        };
        return Ok((stats, Exclusions::default()));
    };
    let seq = schema::refresh_seq(&connection)?;
    let known = recorded(directory, seq)?;
    let guards = guards(&connection, &ctx.exclusions)?;
    let found = listed(&connection, &ctx.exclusions, &guards)?;
    if rewrite == Rewrite::Always || !found.rows.is_empty() || !known.covers(&ctx.exclusions) {
        if let Some(observer) = observer {
            observer.observe(RefreshEvent::Clearing);
        }
        unrecord(directory)?;
        let can_clean = matches!(rewrite, Rewrite::InPlaceIfPossible(expected) if expected == seq)
            && found.rows.is_empty()
            && schema::is_secure_written(&connection)?
            && !has_excluded_diagnostics(&connection, &ctx.exclusions, &guards)?;
        if can_clean {
            clean_in_place(connection, directory)?;
        } else {
            purge(Purge {
                connection,
                exclusions: &ctx.exclusions,
                known: &known,
                guards: &guards,
                found: &found.rows,
                directory,
                staging: &staging,
            })?;
        }
    }
    sync(directory)?;
    record(directory, &known.union(ctx.exclusions.clone()), seq)?;
    let sessions: BTreeSet<_> = found.rows.into_iter().map(|row| row.key).collect();
    let stats = ForgetStats {
        removed: sessions.len() as u64,
        indexes_removed,
        unmatched: ctx.exclusions.clone().without(&found.matching).entries(),
        unrecognized_files: unrecognized(directory)?,
    };
    Ok((stats, found.matching))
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
    matching: Exclusions,
}

pub(super) fn lists_antigravity(exclusions: &Exclusions) -> bool {
    exclusions
        .entries()
        .iter()
        .any(|entry| entry_matches_agent(entry, Agent::Antigravity))
}

#[derive(Default)]
pub(super) struct Descendants(BTreeMap<String, BTreeMap<SessionKey, SessionKey>>);

impl Descendants {
    pub(super) fn load(
        connection: &Connection,
        namespace: Option<&str>,
        exclusions: &Exclusions,
    ) -> Result<Self> {
        let query = "SELECT namespace,id,json_extract(metadata,'$.parent.id') FROM sessions
                     WHERE agent=?1 AND json_extract(metadata,'$.parent.agent')=?1";
        let agent = Agent::Antigravity.as_str();
        let mut statement = match namespace {
            Some(_) => connection.prepare(&format!("{query} AND namespace=?2"))?,
            None => connection.prepare(query)?,
        };
        let mut rows = match namespace {
            Some(namespace) => statement.query((agent, namespace))?,
            None => statement.query([agent])?,
        };
        let mut families = BTreeMap::<String, BTreeMap<SessionKey, Vec<SessionKey>>>::new();
        while let Some(row) = rows.next()? {
            let key = |column| -> rusqlite::Result<SessionKey> {
                Ok(SessionKey {
                    agent: Agent::Antigravity,
                    id: row.get(column)?,
                })
            };
            families
                .entry(row.get(0)?)
                .or_default()
                .entry(key(2)?)
                .or_default()
                .push(key(1)?);
        }

        let mut descendants = Self::default();
        for (namespace, mut children) in families {
            let mut hidden = BTreeMap::new();
            let listed: Vec<_> = children
                .keys()
                .filter(|parent| exclusions.lists(parent))
                .cloned()
                .collect();
            for ancestor in listed {
                let mut pending = vec![ancestor.clone()];
                while let Some(parent) = pending.pop() {
                    for child in children.remove(&parent).into_iter().flatten() {
                        pending.push(child.clone());
                        hidden.insert(child, ancestor.clone());
                    }
                }
            }
            descendants.0.insert(namespace, hidden);
        }
        Ok(descendants)
    }

    pub(super) fn matching(&self, namespace: &str, key: &SessionKey) -> Result<Exclusions> {
        let Some(ancestor) = self.0.get(namespace).and_then(|hidden| hidden.get(key)) else {
            return Ok(Exclusions::default());
        };
        Ok(Exclusions::new([ancestor.clone()].into(), [])?)
    }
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
            let roots: StoredMetaRoots = serde_json::from_str(&roots)?;
            Ok((
                namespace,
                MultiMatcher::new(exclusions, &roots.to_matcher_roots(), Path::new("/")),
            ))
        })
        .collect()
}

fn guard<'a, 'b>(
    guards: &'a BTreeMap<String, MultiMatcher<'b>>,
    namespace: &str,
) -> Result<&'a MultiMatcher<'b>> {
    guards
        .get(namespace)
        .ok_or_else(|| Error::InvalidArgument("index namespace metadata is inconsistent".into()))
}

fn diagnostic_path_matches(source: &str, guard: &MultiMatcher<'_>) -> Exclusions {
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
    let descendants = if lists_antigravity(exclusions) {
        Descendants::load(connection, None, exclusions)?
    } else {
        Descendants::default()
    };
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
        let guard = guard(guards, &namespace)?;
        let mut matching = guard
            .matching(&key, &dependencies)
            .union(descendants.matching(&namespace, &key)?);
        if key.agent == Agent::Antigravity
            && let Some(parent_id) = row.get::<_, Option<String>>(6)?
        {
            let parent = SessionKey {
                agent: Agent::Antigravity,
                id: parent_id,
            };
            matching = matching.union(guard.matching(&parent, &[]));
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
                source: row.get(2)?,
            });
        }
    }
    Ok(found)
}

struct Purge<'a> {
    connection: Connection,
    exclusions: &'a Exclusions,
    known: &'a Exclusions,
    guards: &'a BTreeMap<String, MultiMatcher<'a>>,
    found: &'a BTreeSet<Row>,
    directory: &'a Path,
    staging: &'a Path,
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

fn has_excluded_diagnostics(
    connection: &Connection,
    exclusions: &Exclusions,
    guards: &BTreeMap<String, MultiMatcher<'_>>,
) -> Result<bool> {
    store::has_diagnostic(connection, |namespace, diagnostic| {
        let guard = guard(guards, namespace)?;
        Ok(diagnostic_matches_exclusion(diagnostic, exclusions, guard))
    })
}

fn clean_in_place(connection: Connection, directory: &Path) -> Result<()> {
    connection.execute_batch("PRAGMA wal_autocheckpoint=0;")?;
    postings::merge(&connection)?;
    store::reclaim(&connection)?;
    postings::check_docsize(&connection)?;
    schema::finalize_in_place(connection, directory)
}

fn purge(mut request: Purge<'_>) -> Result<()> {
    let transaction = request.connection.transaction()?;
    schema::ensure_policies(&transaction)?;
    store::record_policy(&transaction, request.known)?;
    for row in request.found {
        store::delete_source(&transaction, &row.namespace, row.key.agent, &row.source)?;
    }

    let removed_sources: BTreeSet<&str> = request
        .found
        .iter()
        .map(|row| row.source.as_str())
        .collect();
    store::retain_diagnostics(&transaction, |namespace, diagnostic| {
        let guard = guard(request.guards, namespace)?;
        Ok(
            !diagnostic_matches_exclusion(diagnostic, request.exclusions, guard)
                && !diagnostic
                    .source
                    .as_deref()
                    .is_some_and(|source| removed_sources.contains(source)),
        )
    })?;
    store::prune_policies(&transaction)?;
    transaction.commit()?;
    postings::merge(&request.connection)?;
    schema::replace_with_copy(request.connection, request.directory, request.staging)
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
    let sessions: BTreeSet<_> = found.rows.into_iter().map(|row| row.key).collect();
    if !sessions.is_empty() {
        return ForgetCheck::holds(sessions.len() as u64);
    }
    let Ok(seq) = schema::refresh_seq(&connection) else {
        return ForgetCheck::not_checked(ForgetCheckReason::IndexUnavailable);
    };
    let Ok(known) = recorded(directory, seq) else {
        return ForgetCheck::not_checked(ForgetCheckReason::IndexUnavailable);
    };
    if known.covers(exclusions) {
        ForgetCheck::clear()
    } else {
        ForgetCheck::not_checked(ForgetCheckReason::NotCleared)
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
