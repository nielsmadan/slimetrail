use super::{lock, schema, search_refresh, store};
use crate::{
    Agent, Context, Error, Exclusions, ForgetOptions, ForgetStats, Observer, RefreshEvent, Result,
    Roots, SessionKey, exclude::Guard,
};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{ErrorKind, Write},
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

/// Keeps the record true while a writer adds sessions.
pub(super) struct Cleared {
    directory: PathBuf,
    guard: Guard,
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
        Ok(Self {
            guard: Guard::new(&known, &ctx.roots, &ctx.cwd),
            directory,
            seq,
        })
    }

    pub(super) fn advance(&mut self, seq: i64) -> Result<()> {
        self.seq = seq;
        self.record()
    }

    pub(super) fn admit(
        &mut self,
        ctx: &Context,
        key: &SessionKey,
        dependencies: &[PathBuf],
    ) -> Result<()> {
        if !self.guard.excludes(key, dependencies) {
            return Ok(());
        }
        let kept = self.guard.without_entries_for(key, dependencies);
        self.guard = Guard::new(&kept, &ctx.roots, &ctx.cwd);
        self.record()
    }

    pub(super) fn distrust(&mut self, ctx: &Context) -> Result<()> {
        self.guard = Guard::new(&Exclusions::default(), &ctx.roots, &ctx.cwd);
        self.record()
    }

    fn record(&self) -> Result<()> {
        record(&self.directory, self.guard.exclusions(), self.seq)
    }
}

pub(super) fn ensure(
    ctx: &Context,
    directory: &Path,
    timeout: Duration,
    observer: Option<&dyn Observer>,
) -> Result<()> {
    if ctx.exclusions.is_empty() {
        return Ok(());
    }
    sweep_scratch(ctx)?;
    let started = Instant::now();
    loop {
        let left = timeout.saturating_sub(started.elapsed());
        {
            let _lease = lock::Lease::shared(directory, left).map_err(|error| match error {
                Error::IndexBusy => Error::ExclusionsBusy,
                other => other,
            })?;
            if clean(&ctx.exclusions, directory)? {
                return Ok(());
            }
        }
        if let Some(_alone) = lock::alone(directory, left.min(RETRY))? {
            return scrub(ctx, directory, &Rewrite::IfNeeded, observer).map(|_| ());
        }
        if started.elapsed() >= timeout {
            return Err(Error::ExclusionsBusy);
        }
    }
}

pub(super) fn ensure_existing(ctx: &Context, timeout: Duration) -> Result<()> {
    if ctx.exclusions.is_empty() {
        return Ok(());
    }
    if !exists(&ctx.cwd.join(&ctx.index_dir))? {
        return sweep_scratch(ctx);
    }
    let directory = lock::validate(ctx)?;
    ensure(ctx, &directory, timeout, None)?;
    lock::sweep_existing(&directory.join("staging"))
}

pub(crate) fn forget(
    ctx: &Context,
    ForgetOptions { wait, observer }: &ForgetOptions<'_>,
) -> Result<ForgetStats> {
    if ctx.exclusions.is_empty() {
        return Ok(ForgetStats::default());
    }
    sweep_scratch(ctx)?;
    if !exists(&ctx.cwd.join(&ctx.index_dir))? {
        return Ok(ForgetStats::default());
    }
    let directory = lock::validate(ctx)?;
    let _alone = lock::alone(&directory, *wait)?.ok_or(Error::ExclusionsBusy)?;
    scrub(ctx, &directory, &Rewrite::Always, *observer)
}

fn sweep_scratch(ctx: &Context) -> Result<()> {
    if let Some(scratch) = &ctx.scratch_dir
        && exists(&ctx.cwd.join(scratch))?
    {
        lock::sweep_existing(&lock::validate_destination(ctx, scratch, "scratch")?)?;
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
        return Ok(recorded(directory, 0)?.covers(exclusions));
    };
    let seq = schema::refresh_seq(&connection)?;
    Ok(recorded(directory, seq)?.covers(exclusions) && listed(&connection, exclusions)?.is_empty())
}

#[derive(PartialEq, Eq)]
enum Rewrite {
    Always,
    IfNeeded,
}

/// The caller must be the only process using the index.
fn scrub(
    ctx: &Context,
    directory: &Path,
    rewrite: &Rewrite,
    observer: Option<&dyn Observer>,
) -> Result<ForgetStats> {
    schema::preflight(directory)?;
    let staging = directory.join("staging");
    lock::clear(&staging)?;
    search_refresh::restrict(directory, &ctx.exclusions)?;
    let indexes_removed = remove_other_indexes(directory)?;
    let Some(connection) = schema::editable(directory)? else {
        record(directory, &ctx.exclusions, 0)?;
        return Ok(ForgetStats {
            indexes_removed,
            ..ForgetStats::default()
        });
    };
    let seq = schema::refresh_seq(&connection)?;
    let known = recorded(directory, seq)?;
    let found = listed(&connection, &ctx.exclusions)?;
    if *rewrite == Rewrite::Always || !found.is_empty() || !known.covers(&ctx.exclusions) {
        if let Some(observer) = observer {
            observer.observe(RefreshEvent::Clearing);
        }
        unrecord(directory)?;
        purge(connection, &found, directory, &staging)?;
    }
    record(directory, &known.union(ctx.exclusions.clone()), seq)?;
    let sessions: BTreeSet<_> = found.into_iter().map(|row| row.key).collect();
    Ok(ForgetStats {
        removed: sessions.len() as u64,
        indexes_removed,
    })
}

fn remove_other_indexes(directory: &Path) -> Result<u64> {
    let others = schema::others(directory)?;
    others.iter().try_for_each(|path| schema::remove(path))?;
    let outdated = schema::outdated(&directory.join(schema::DATABASE))?;
    if outdated {
        schema::remove_database(directory, schema::DATABASE)?;
    }
    let databases = others
        .iter()
        .filter(|path| path.extension().is_some_and(|end| end == "sqlite3"))
        .count();
    Ok(databases as u64 + u64::from(outdated))
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Row {
    namespace: String,
    key: SessionKey,
    source: String,
}

fn listed(connection: &Connection, exclusions: &Exclusions) -> Result<BTreeSet<Row>> {
    let guards = connection
        .prepare("SELECT namespace,roots FROM meta")?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .map(|row| {
            let (namespace, roots): (String, String) = row?;
            let roots: Roots = serde_json::from_str(&roots)?;
            Ok((namespace, Guard::new(exclusions, &roots, Path::new("/"))))
        })
        .collect::<Result<BTreeMap<_, _>>>()?;
    let mut statement = connection.prepare(
        "SELECT namespace,agent,source,id,dependencies FROM sources UNION ALL SELECT namespace,agent,source,id,'[]' FROM sessions",
    )?;
    let mut rows = statement.query([])?;
    let mut found = BTreeSet::new();
    while let Some(row) = rows.next()? {
        let namespace: String = row.get(0)?;
        let key = SessionKey {
            agent: row.get::<_, String>(1)?.parse::<Agent>()?,
            id: row.get(3)?,
        };
        let dependencies: Vec<PathBuf> = serde_json::from_str(&row.get::<_, String>(4)?)?;
        let guard = guards.get(&namespace).ok_or_else(|| {
            Error::InvalidArgument("index namespace metadata is inconsistent".into())
        })?;
        if guard.excludes(&key, &dependencies) {
            found.insert(Row {
                namespace,
                key,
                source: row.get(2)?,
            });
        }
    }
    Ok(found)
}

fn purge(
    mut connection: Connection,
    found: &BTreeSet<Row>,
    directory: &Path,
    staging: &Path,
) -> Result<()> {
    let transaction = connection.transaction()?;
    for row in found {
        store::delete_source(&transaction, &row.namespace, row.key.agent, &row.source)?;
    }
    transaction.commit()?;
    // Deleted postings stay in the full-text segments until those are merged.
    connection.execute("INSERT INTO search_fts(search_fts) VALUES('optimize')", [])?;
    schema::replace_with_copy(connection, directory, staging)
}
