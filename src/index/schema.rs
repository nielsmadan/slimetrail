use super::{
    hooks,
    lock::{self, check_file, io},
    postings,
};
use crate::{Coverage, Error, Result};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use std::{
    fs::{self, OpenOptions},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    time::Duration,
};

pub const VERSION: u32 = 10;
pub const DATABASE: &str = "index-v10.sqlite3";
const LAYOUT: i32 = 2;
const RECLAIM_PAGES: u32 = 4000;
const SIDECARS: [&str; 3] = ["-wal", "-shm", "-journal"];

const SCHEMA: &str = "
PRAGMA auto_vacuum=INCREMENTAL;
CREATE TABLE meta(namespace TEXT PRIMARY KEY, version INTEGER NOT NULL, roots TEXT NOT NULL);
CREATE TABLE settings(id INTEGER PRIMARY KEY CHECK(id=1), refresh_seq INTEGER NOT NULL, coverage TEXT NOT NULL, coverage_pending TEXT);
CREATE TABLE refresh_runs(
 namespace TEXT NOT NULL REFERENCES meta(namespace), agent TEXT NOT NULL,
 generation INTEGER NOT NULL, status TEXT NOT NULL, diagnostics TEXT NOT NULL,
 published INTEGER, published_seq INTEGER,
 PRIMARY KEY(namespace,agent)
);
CREATE TABLE sources(
 namespace TEXT NOT NULL, agent TEXT NOT NULL, source TEXT NOT NULL,
 id TEXT NOT NULL, dependencies TEXT NOT NULL, fingerprint TEXT NOT NULL, policy TEXT NOT NULL,
 status TEXT NOT NULL, recheck INTEGER NOT NULL DEFAULT 0, diagnostics TEXT NOT NULL, generation INTEGER NOT NULL, state TEXT,
 PRIMARY KEY(namespace,agent,source),
 FOREIGN KEY(namespace,agent) REFERENCES refresh_runs(namespace,agent)
);
CREATE TABLE sessions(
 namespace TEXT NOT NULL, agent TEXT NOT NULL, id TEXT NOT NULL, source TEXT NOT NULL,
 metadata TEXT NOT NULL,
 PRIMARY KEY(namespace,agent,id), UNIQUE(namespace,agent,id,source),
 FOREIGN KEY(namespace,agent,source) REFERENCES sources(namespace,agent,source) ON DELETE CASCADE
);
CREATE TABLE entries(
 namespace TEXT NOT NULL, agent TEXT NOT NULL, id TEXT NOT NULL, source TEXT NOT NULL,
 entry_index INTEGER NOT NULL, source_id TEXT NOT NULL, timestamp INTEGER, timestamp_raw TEXT,
 role TEXT NOT NULL, kind TEXT NOT NULL, subtype TEXT, tool_name TEXT, automated INTEGER NOT NULL, origin TEXT NOT NULL,
 searchable TEXT NOT NULL, tail_start INTEGER NOT NULL, text_tail TEXT NOT NULL, text TEXT NOT NULL,
 PRIMARY KEY(namespace,agent,id,source,entry_index),
 FOREIGN KEY(namespace,agent,id,source) REFERENCES sessions(namespace,agent,id,source) ON DELETE CASCADE DEFERRABLE INITIALLY DEFERRED
);
CREATE TABLE search_documents(
 document_id INTEGER PRIMARY KEY,
 namespace TEXT NOT NULL, agent TEXT NOT NULL, id TEXT NOT NULL, source TEXT NOT NULL,
 entry_index INTEGER, kind TEXT NOT NULL, text_start INTEGER NOT NULL,
 has_nul INTEGER NOT NULL,
 FOREIGN KEY(namespace,agent,id,source) REFERENCES sessions(namespace,agent,id,source) ON DELETE CASCADE DEFERRABLE INITIALLY DEFERRED,
 FOREIGN KEY(namespace,agent,id,source,entry_index) REFERENCES entries(namespace,agent,id,source,entry_index) ON DELETE CASCADE DEFERRABLE INITIALLY DEFERRED
);
CREATE INDEX documents_session ON search_documents(namespace,agent,id,source,entry_index);
CREATE INDEX documents_nul ON search_documents(namespace,document_id) WHERE has_nul=1;
CREATE VIRTUAL TABLE search_fts USING fts5(folded,content='',contentless_delete=1,tokenize='trigram case_sensitive 1',detail=full);
CREATE TABLE throughput(agent TEXT NOT NULL, coverage TEXT NOT NULL, bytes INTEGER NOT NULL, micros INTEGER NOT NULL, PRIMARY KEY(agent,coverage));
";

const POLICIES: &str =
    "CREATE TABLE IF NOT EXISTS policies(policy TEXT PRIMARY KEY, exclusions TEXT NOT NULL);";

const PENDING_DROPS: &str = "CREATE TABLE IF NOT EXISTS pending_drops(id INTEGER PRIMARY KEY CHECK(id=1), refresh_seq INTEGER NOT NULL, record TEXT NOT NULL, exclusions TEXT NOT NULL);";

const POLICY_MATCHES: &str = "
CREATE TABLE IF NOT EXISTS policy_matches(namespace TEXT NOT NULL, policy TEXT NOT NULL, matched TEXT NOT NULL, PRIMARY KEY(namespace,policy)) WITHOUT ROWID;
CREATE TRIGGER IF NOT EXISTS policy_matches_added AFTER INSERT ON sources WHEN new.agent='antigravity'
 BEGIN DELETE FROM policy_matches WHERE namespace=new.namespace AND policy=new.policy; END;
CREATE TRIGGER IF NOT EXISTS policy_matches_changed AFTER UPDATE ON sources WHEN new.agent='antigravity'
 BEGIN DELETE FROM policy_matches WHERE namespace=new.namespace AND policy=new.policy; END;
CREATE TRIGGER IF NOT EXISTS policy_matches_policy AFTER DELETE ON policies
 BEGIN DELETE FROM policy_matches WHERE policy=old.policy; END;
";

// Links read before the indexed text say nothing about it. The triggers also serve builds that do not
// know the table.
const CONVERSATION_LINKS: &str = "
CREATE TABLE IF NOT EXISTS conversation_links(namespace TEXT NOT NULL, database TEXT NOT NULL, id TEXT NOT NULL, links TEXT NOT NULL, PRIMARY KEY(namespace,database)) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS conversation_links_id ON conversation_links(namespace,id);
CREATE TRIGGER IF NOT EXISTS conversation_links_source AFTER DELETE ON sources
 WHEN old.agent='antigravity'
 BEGIN DELETE FROM conversation_links WHERE namespace=old.namespace AND id=old.id; END;
CREATE TRIGGER IF NOT EXISTS conversation_links_added AFTER INSERT ON sources WHEN new.agent='antigravity'
 BEGIN DELETE FROM conversation_links WHERE namespace=new.namespace AND id=new.id; END;
CREATE TRIGGER IF NOT EXISTS conversation_links_changed AFTER UPDATE OF fingerprint ON sources
 WHEN new.agent='antigravity' AND old.fingerprint<>new.fingerprint
 BEGIN DELETE FROM conversation_links WHERE namespace=new.namespace AND id=new.id; END;
";

const SECURE_WRITES: &str = "
CREATE TABLE IF NOT EXISTS secure_writes(id INTEGER PRIMARY KEY CHECK(id=1), refresh_seq INTEGER NOT NULL);
CREATE TRIGGER IF NOT EXISTS secure_writes_rebuild AFTER UPDATE OF coverage_pending ON settings BEGIN DELETE FROM secure_writes; END;
";

// Builds before `secure_delete=ON` clear sessions without advancing `refresh_seq`, but each of them
// updates every run first.
const SECURE_WRITES_GUARD: &str = "
CREATE TRIGGER IF NOT EXISTS secure_writes_guard AFTER UPDATE ON refresh_runs WHEN (SELECT secure_delete FROM pragma_secure_delete)<>1 BEGIN DELETE FROM secure_writes; END;
";

pub(super) const DOCUMENTS_DELETE: &str = "CREATE TRIGGER documents_delete AFTER DELETE ON search_documents BEGIN DELETE FROM search_fts WHERE rowid=old.document_id; END;";

fn create(connection: &Connection) -> Result<()> {
    connection.execute_batch(SCHEMA)?;
    ensure_policies(connection)?;
    ensure_pending_drops(connection)?;
    ensure_conversation_links(connection)?;
    ensure_policy_matches(connection)?;
    mark_secure_written(connection, 0)?;
    connection.execute_batch(SECURE_WRITES_GUARD)?;
    connection.execute_batch(DOCUMENTS_DELETE)?;
    connection.pragma_update(None, "application_id", LAYOUT)?;
    connection.pragma_update(None, "user_version", VERSION)?;
    Ok(())
}

fn layout(connection: &Connection) -> Result<i32> {
    Ok(connection.query_row("PRAGMA application_id", [], |r| r.get(0))?)
}

fn check_layout(connection: &Connection) -> Result<()> {
    match layout(connection)? {
        LAYOUT => Ok(()),
        older if older < LAYOUT => Err(Error::InvalidArgument(
            "index layout is outdated; it is rebuilt once no other slimetrail process has it open"
                .into(),
        )),
        _ => Err(version_mismatch()),
    }
}

pub(super) fn preflight(directory: &Path) -> Result<()> {
    for suffix in ["", "-wal", "-shm", "-journal"] {
        check_file(&directory.join(format!("{DATABASE}{suffix}")))?;
    }
    Ok(())
}

fn configure(connection: &Connection) -> Result<()> {
    connection.busy_timeout(Duration::from_secs(30))?;
    connection.execute_batch(
        "PRAGMA foreign_keys=ON; PRAGMA synchronous=NORMAL; PRAGMA journal_size_limit=67108864; PRAGMA secure_delete=ON;",
    )?;
    Ok(())
}

fn version(connection: &Connection) -> Result<u32> {
    Ok(connection.query_row("PRAGMA user_version", [], |r| r.get(0))?)
}

fn check_namespace(connection: &Connection, namespace: &str, roots: &str) -> Result<bool> {
    let stored: Option<(u32, String)> = connection
        .query_row(
            "SELECT version,roots FROM meta WHERE namespace=?",
            [namespace],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    match stored {
        None => Ok(false),
        Some(stored) if stored == (VERSION, roots.into()) => Ok(true),
        Some(_) => Err(Error::InvalidArgument(
            "index namespace metadata is inconsistent".into(),
        )),
    }
}

pub(super) fn open(
    directory: &Path,
    namespaces: &lock::Namespaces,
    coverage: Coverage,
) -> Result<Connection> {
    let path = directory.join(DATABASE);
    preflight(directory)?;
    if !path.exists() {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .map_err(|e| io(&path, e))?;
    }
    let mut connection = Connection::open_with_flags(
        &path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    configure(&connection)?;
    if version(&connection)? == 0 {
        connection.execute_batch("PRAGMA auto_vacuum=INCREMENTAL;")?;
        enter_wal(&connection)?;
    }
    let transaction =
        connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    match version(&transaction)? {
        0 => create(&transaction)?,
        VERSION => {
            check_layout(&transaction)?;
            ensure_policies(&transaction)?;
            ensure_pending_drops(&transaction)?;
            ensure_conversation_links(&transaction)?;
            ensure_policy_matches(&transaction)?;
        }
        _ => {
            return Err(version_mismatch());
        }
    }
    for (namespace, roots) in namespaces.metas() {
        transaction.execute(
            "INSERT INTO meta(namespace,version,roots) VALUES(?1,?2,?3) ON CONFLICT(namespace) DO NOTHING",
            (namespace, VERSION, roots),
        )?;
        check_namespace(&transaction, namespace, roots)?;
    }
    transaction.execute(
        "INSERT INTO settings(id,refresh_seq,coverage) VALUES(1,0,?1) ON CONFLICT(id) DO NOTHING",
        [coverage.as_str()],
    )?;
    transaction.commit()?;
    Ok(connection)
}

fn version_mismatch() -> Error {
    Error::InvalidArgument("index schema version does not match its filename".into())
}

fn unbuilt() -> Result<Connection> {
    let connection = Connection::open_in_memory()?;
    create(&connection)?;
    Ok(connection)
}

pub(super) fn read(directory: &Path, namespaces: &lock::Namespaces) -> Result<Connection> {
    preflight(directory)?;
    let Some(connection) = existing(directory)? else {
        return unbuilt();
    };
    for (namespace, roots) in namespaces.metas() {
        check_namespace(&connection, namespace, roots)?;
    }
    Ok(connection)
}

pub(super) fn refresh_seq(connection: &Connection) -> Result<i64> {
    Ok(connection
        .query_row("SELECT refresh_seq FROM settings WHERE id=1", [], |r| {
            r.get(0)
        })
        .optional()?
        .unwrap_or(0))
}

pub(super) fn ensure_policies(connection: &Connection) -> Result<()> {
    connection.execute_batch(POLICIES)?;
    Ok(())
}

fn ensure_pending_drops(connection: &Connection) -> Result<()> {
    connection.execute_batch(PENDING_DROPS)?;
    Ok(())
}

/// Entries that drops took out of the record, as JSON, and the text of the record beside them.
pub(super) struct PendingDrops {
    pub(super) record: String,
    pub(super) exclusions: String,
}

/// What was saved last, if no refresh began since.
pub(super) fn pending_drops(connection: &Connection) -> Result<Option<PendingDrops>> {
    if !has_table(connection, "pending_drops")? {
        return Ok(None);
    }
    Ok(connection
        .query_row(
            "SELECT p.record,p.exclusions FROM pending_drops p
             JOIN settings s ON s.id=1 AND s.refresh_seq=p.refresh_seq",
            [],
            |row| {
                Ok(PendingDrops {
                    record: row.get(0)?,
                    exclusions: row.get(1)?,
                })
            },
        )
        .optional()?)
}

pub(super) fn save_pending_drops(
    connection: &Connection,
    seq: i64,
    drops: &PendingDrops,
) -> Result<()> {
    connection.execute(
        "INSERT INTO pending_drops(id,refresh_seq,record,exclusions) VALUES(1,?1,?2,?3)
         ON CONFLICT(id) DO UPDATE SET refresh_seq=excluded.refresh_seq,record=excluded.record,exclusions=excluded.exclusions",
        (seq, &drops.record, &drops.exclusions),
    )?;
    Ok(())
}

pub(super) fn remove_pending_drops(connection: &Connection) -> Result<()> {
    if has_table(connection, "pending_drops")? {
        connection.execute("DELETE FROM pending_drops", [])?;
    }
    Ok(())
}

pub(super) fn ensure_conversation_links(connection: &Connection) -> Result<()> {
    connection.execute_batch(CONVERSATION_LINKS)?;
    Ok(())
}

pub(super) fn ensure_policy_matches(connection: &Connection) -> Result<()> {
    connection.execute_batch(POLICY_MATCHES)?;
    Ok(())
}

fn has(connection: &Connection, kind: &str, name: &str) -> Result<bool> {
    Ok(connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type=?1 AND name=?2)",
        [kind, name],
        |r| r.get(0),
    )?)
}

pub(super) fn has_table(connection: &Connection, name: &str) -> Result<bool> {
    has(connection, "table", name)
}

pub(super) fn has_policies(connection: &Connection) -> Result<bool> {
    has_table(connection, "policies")
}

/// Installs the trigger that keeps `secure_writes` true while older builds share the index. Without
/// it the row counts only if the index is `known_clean`: an older build may have stopped half-way.
pub(super) fn guard_secure_writes(connection: &Connection, known_clean: bool) -> Result<()> {
    if has(connection, "trigger", "secure_writes_guard")?
        || !has_table(connection, "secure_writes")?
    {
        return Ok(());
    }
    if !known_clean {
        connection.execute("DELETE FROM secure_writes", [])?;
    }
    connection.execute_batch(SECURE_WRITES_GUARD)?;
    Ok(())
}

pub(super) fn is_secure_written(connection: &Connection) -> Result<bool> {
    if !has_table(connection, "secure_writes")? {
        return Ok(false);
    }
    let pending: Option<String> = connection
        .query_row(
            "SELECT coverage_pending FROM settings WHERE id=1",
            [],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    if pending.is_some() {
        return Ok(false);
    }
    let stored: Option<i64> = connection
        .query_row(
            "SELECT refresh_seq FROM secure_writes WHERE id=1",
            [],
            |r| r.get(0),
        )
        .optional()?;
    Ok(stored == Some(refresh_seq(connection)?))
}

pub(super) fn advance_secure_written(connection: &Connection, from: i64, to: i64) -> Result<()> {
    if has_table(connection, "secure_writes")? {
        connection.execute(
            "UPDATE secure_writes SET refresh_seq=?2 WHERE id=1 AND refresh_seq=?1",
            (from, to),
        )?;
    }
    Ok(())
}

pub(super) fn mark_secure_written(connection: &Connection, seq: i64) -> Result<()> {
    connection.execute_batch(SECURE_WRITES)?;
    connection.execute(
        "INSERT INTO secure_writes(id,refresh_seq) VALUES(1,?1) ON CONFLICT(id) DO UPDATE SET refresh_seq=excluded.refresh_seq",
        [seq],
    )?;
    Ok(())
}

pub(super) fn coverage(connection: &Connection) -> Result<Option<(Coverage, Option<Coverage>)>> {
    let stored: Option<(String, Option<String>)> = connection
        .query_row(
            "SELECT coverage,coverage_pending FROM settings WHERE id=1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    stored
        .map(|(coverage, pending)| {
            Ok((
                coverage.parse()?,
                pending.as_deref().map(str::parse).transpose()?,
            ))
        })
        .transpose()
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Effective {
    pub coverage: Coverage,
    pub stored: Option<Coverage>,
    pub pending: Option<Coverage>,
    pub locked: bool,
}

pub(super) const fn effective(
    stored: Option<(Coverage, Option<Coverage>)>,
    used: bool,
    configured: Coverage,
) -> Effective {
    let Some((stored, pending)) = stored else {
        return Effective {
            coverage: configured,
            stored: None,
            pending: None,
            locked: false,
        };
    };
    let locked = pending.is_some() || used;
    Effective {
        coverage: if locked { stored } else { configured },
        stored: Some(stored),
        pending,
        locked,
    }
}

pub(super) fn effective_coverage(
    connection: &Connection,
    configured: Coverage,
) -> Result<Effective> {
    let stored = coverage(connection)?;
    let used = match stored {
        Some((_, None)) => connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM refresh_runs WHERE published>=1) OR EXISTS(SELECT 1 FROM sources)",
            [],
            |r| r.get(0),
        )?,
        _ => false,
    };
    Ok(effective(stored, used, configured))
}

pub(super) fn set_coverage(connection: &Connection, coverage: Coverage) -> Result<()> {
    connection.execute(
        "UPDATE settings SET coverage=?1 WHERE id=1",
        [coverage.as_str()],
    )?;
    Ok(())
}

fn read_only(path: &Path) -> Result<Connection> {
    let connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    connection.busy_timeout(Duration::from_secs(30))?;
    Ok(connection)
}

pub(super) fn outdated(path: &Path) -> Result<bool> {
    if !check_file(path)? {
        return Ok(false);
    }
    let connection = read_only(path)?;
    Ok(version(&connection)? == VERSION && layout(&connection)? < LAYOUT)
}

fn holds_data(path: &Path) -> bool {
    let visible = || -> Result<bool> {
        if !check_file(path)? {
            return Ok(false);
        }
        let connection = read_only(path)?;
        if version(&connection)? != VERSION || layout(&connection)? != LAYOUT {
            return Ok(false);
        }
        Ok(connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM sessions t JOIN sources s ON s.namespace=t.namespace AND s.agent=t.agent AND s.source=t.source JOIN refresh_runs r ON r.namespace=s.namespace AND r.agent=s.agent WHERE r.published>=1 AND s.status IN ('fresh','partial') AND s.generation>=r.published)",
            [],
            |r| r.get(0),
        )?)
    };
    visible().unwrap_or(false)
}

pub(super) fn remove(path: &Path) -> Result<()> {
    if check_file(path)? {
        fs::remove_file(path).map_err(|e| io(path, e))?;
    }
    Ok(())
}

fn database_files(directory: &Path) -> impl Iterator<Item = PathBuf> {
    SIDECARS
        .into_iter()
        .chain([""])
        .map(|suffix| directory.join(format!("{DATABASE}{suffix}")))
}

pub(super) fn leftover(directory: &Path) -> Result<bool> {
    for path in database_files(directory) {
        if check_file(&path)? {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(super) fn remove_database(directory: &Path) -> Result<()> {
    database_files(directory).try_for_each(|path| remove(&path))
}

pub(super) fn is_index_file(name: &str) -> bool {
    file_version(name) == Some(VERSION)
}

fn file_version(name: &str) -> Option<u32> {
    let (digits, suffix) = name
        .strip_prefix("index-v")
        .and_then(|rest| rest.split_once(".sqlite3"))?;
    digits.parse().ok().filter(|version: &u32| {
        digits == version.to_string() && (suffix.is_empty() || SIDECARS.contains(&suffix))
    })
}

fn files(directory: &Path, wanted: impl Fn(u32) -> bool) -> Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    for entry in fs::read_dir(directory).map_err(|e| io(directory, e))? {
        let entry = entry.map_err(|e| io(directory, e))?;
        if file_version(&entry.file_name().to_string_lossy()).is_some_and(&wanted) {
            found.push(entry.path());
        }
    }
    found.sort_by_key(|path| path.to_string_lossy().ends_with(".sqlite3"));
    Ok(found)
}

pub(super) fn others(directory: &Path) -> Result<Vec<PathBuf>> {
    files(directory, |version| version != VERSION)
}

fn flagged(directory: &Path, flag: OpenFlags) -> Result<Option<Connection>> {
    let path = directory.join(DATABASE);
    if !check_file(&path)? {
        return Ok(None);
    }
    let connection = Connection::open_with_flags(&path, flag | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    configure(&connection)?;
    match version(&connection)? {
        0 => Ok(None),
        VERSION => check_layout(&connection).map(|()| Some(connection)),
        _ => Err(version_mismatch()),
    }
}

pub(super) fn existing(directory: &Path) -> Result<Option<Connection>> {
    flagged(directory, OpenFlags::SQLITE_OPEN_READ_ONLY)
}

pub(super) enum ImmutableOpen {
    Missing,
    Uninitialized,
    OtherVersion,
    Open(Connection),
}

pub(super) fn has_active_sidecars(directory: &Path) -> Result<bool> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    for suffix in ["-wal", "-journal"] {
        let path = directory.join(format!("{DATABASE}{suffix}"));
        match fs::symlink_metadata(&path) {
            Ok(meta)
                if meta.is_file()
                    && meta.nlink() == 1
                    && meta.permissions().mode() & 0o777 == 0o600 =>
            {
                if meta.len() > 0 {
                    return Ok(true);
                }
            }
            Ok(meta) if meta.nlink() == 0 => {}
            Ok(_) => {
                return Err(Error::InvalidArgument(
                    "index files must be private regular files with mode 0600".into(),
                ));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(io(&path, e)),
        }
    }
    Ok(false)
}

fn immutable_uri(path: &Path) -> Result<String> {
    let raw = path
        .to_str()
        .ok_or_else(|| Error::InvalidArgument("index path is not valid UTF-8".into()))?;
    let mut encoded = String::with_capacity(raw.len() + 22);
    encoded.push_str("file://");
    for ch in raw.chars() {
        match ch {
            '%' => encoded.push_str("%25"),
            '?' => encoded.push_str("%3F"),
            '#' => encoded.push_str("%23"),
            _ => encoded.push(ch),
        }
    }
    encoded.push_str("?immutable=1");
    Ok(encoded)
}

pub(super) fn open_immutable(directory: &Path) -> Result<ImmutableOpen> {
    let path = directory.join(DATABASE);
    if !check_file(&path)? {
        return Ok(ImmutableOpen::Missing);
    }
    let uri = immutable_uri(&path)?;
    let connection = Connection::open_with_flags(
        uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    match version(&connection)? {
        0 => Ok(ImmutableOpen::Uninitialized),
        VERSION => {
            if layout(&connection)? == LAYOUT {
                Ok(ImmutableOpen::Open(connection))
            } else {
                Ok(ImmutableOpen::OtherVersion)
            }
        }
        _ => Ok(ImmutableOpen::OtherVersion),
    }
}

pub(super) fn editable(directory: &Path) -> Result<Option<Connection>> {
    flagged(directory, OpenFlags::SQLITE_OPEN_READ_WRITE)
}

fn checkpoint_truncate(connection: &Connection) -> Result<()> {
    connection.busy_timeout(Duration::from_secs(1))?;
    let (busy, log, checkpointed): (i64, i64, i64) =
        connection.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?;
    if busy != 0 || log < 0 || log != checkpointed {
        return Err(Error::ExclusionsBusy);
    }
    Ok(())
}

pub(super) fn size(connection: &Connection) -> Result<u64> {
    let pages = |pragma: &str| connection.query_row(pragma, [], |r| r.get::<_, u64>(0));
    Ok(pages("PRAGMA page_count")? * pages("PRAGMA page_size")?)
}

pub(super) fn free_pages(connection: &Connection) -> Result<u64> {
    Ok(connection.query_row("PRAGMA freelist_count", [], |r| r.get(0))?)
}

pub(super) fn reclaim(connection: &Connection) -> Result<()> {
    vacuum(connection, "PRAGMA incremental_vacuum")
}

pub(super) fn reclaim_part(connection: &Connection) -> Result<()> {
    let before = free_pages(connection)?;
    vacuum(
        connection,
        &format!("PRAGMA incremental_vacuum({RECLAIM_PAGES})"),
    )?;
    if free_pages(connection)? >= before {
        return Err(Error::ExclusionsRemain);
    }
    Ok(())
}

fn vacuum(connection: &Connection, pragma: &str) -> Result<()> {
    let mut statement = connection.prepare(pragma)?;
    let mut rows = statement.query([])?;
    while rows.next()?.is_some() {}
    Ok(())
}

/// The caller must be the only process using the index.
pub(super) fn finalize_in_place(connection: Connection, directory: &Path) -> Result<()> {
    reclaim(&connection)?;
    if free_pages(&connection)? != 0 {
        return Err(Error::ExclusionsRemain);
    }
    postings::check_docsize(&connection)?;
    checkpoint_truncate(&connection)?;
    connection.close().map_err(|(_, error)| error)?;
    if has_active_sidecars(directory)? {
        return Err(Error::ExclusionsBusy);
    }
    let path = directory.join(DATABASE);
    fs::File::open(&path)
        .and_then(|file| file.sync_all())
        .map_err(|e| io(&path, e))
}

/// The caller must be the only process using the index.
pub(super) fn replace_with_copy(
    connection: Connection,
    directory: &Path,
    staging: &Path,
) -> Result<()> {
    let path = directory.join(DATABASE);
    let workspace = lock::workspace(staging)?;
    let copy = workspace.path().join(DATABASE);
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&copy)
        .map_err(|e| io(&copy, e))?;
    let target = copy
        .to_str()
        .ok_or_else(|| Error::InvalidArgument("index directory path is not valid UTF-8".into()))?;
    // Truncate the WAL to free space for the copy.
    checkpoint_truncate(&connection)?;
    connection.execute("VACUUM INTO ?1", [target])?;
    connection.close().map_err(|(_, error)| error)?;
    let mut fresh = Connection::open_with_flags(
        &copy,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    let tx = fresh.transaction()?;
    mark_secure_written(&tx, refresh_seq(&tx)?)?;
    tx.execute_batch(SECURE_WRITES_GUARD)?;
    tx.commit()?;
    enter_wal(&fresh)?;
    postings::check_docsize(&fresh)?;
    fresh.close().map_err(|(_, error)| error)?;
    fs::File::open(&copy)
        .and_then(|file| file.sync_all())
        .map_err(|e| io(&copy, e))?;
    // Remove the old WAL before renaming the copy to prevent replay against the new database.
    for suffix in SIDECARS {
        remove(&directory.join(format!("{DATABASE}{suffix}")))?;
    }
    hooks::reached("copied");
    fs::rename(&copy, &path).map_err(|e| io(&path, e))
}

fn enter_wal(connection: &Connection) -> Result<()> {
    let mode: String = connection.query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))?;
    if mode != "wal" {
        return Err(Error::InvalidArgument(
            "index database could not enter WAL mode".into(),
        ));
    }
    Ok(())
}

pub(super) fn prune(directory: &Path) -> Result<()> {
    let current = directory.join(DATABASE);
    if outdated(&current)? {
        remove_database(directory)?;
    }
    if !holds_data(&current) {
        return Ok(());
    }
    files(directory, |version| version < VERSION)?
        .iter()
        .try_for_each(|path| remove(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with_free_pages(auto_vacuum: &str) -> Connection {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(&format!(
                "PRAGMA auto_vacuum={auto_vacuum}; CREATE TABLE t(b);
                INSERT INTO t SELECT zeroblob(20000000); DELETE FROM t;"
            ))
            .unwrap();
        connection
    }

    #[test]
    fn free_pages_are_reclaimed_in_parts() {
        let connection = with_free_pages("INCREMENTAL");
        let before = free_pages(&connection).unwrap();
        reclaim_part(&connection).unwrap();
        assert_eq!(free_pages(&connection).unwrap(), before - 4000);
    }

    #[test]
    fn reclaiming_reports_free_pages_that_stay() {
        let part = reclaim_part(&with_free_pages("NONE"));
        assert!(matches!(part, Err(Error::ExclusionsRemain)));
    }

    #[test]
    fn configured_coverage_applies_until_the_index_holds_data() {
        assert_eq!(
            effective(None, false, Coverage::Full),
            Effective {
                coverage: Coverage::Full,
                stored: None,
                pending: None,
                locked: false,
            }
        );
        assert_eq!(
            effective(Some((Coverage::Compact, None)), false, Coverage::Full),
            Effective {
                coverage: Coverage::Full,
                stored: Some(Coverage::Compact),
                pending: None,
                locked: false,
            }
        );
        assert_eq!(
            effective(Some((Coverage::Compact, None)), true, Coverage::Full),
            Effective {
                coverage: Coverage::Compact,
                stored: Some(Coverage::Compact),
                pending: None,
                locked: true,
            }
        );
    }

    #[test]
    fn a_pending_rebuild_locks_the_stored_coverage() {
        assert_eq!(
            effective(
                Some((Coverage::Compact, Some(Coverage::Full))),
                false,
                Coverage::Full
            ),
            Effective {
                coverage: Coverage::Compact,
                stored: Some(Coverage::Compact),
                pending: Some(Coverage::Full),
                locked: true,
            }
        );
    }

    #[test]
    fn immutable_uri_encodes_reserved_uri_characters_and_opens_without_sidecars() {
        let dir = tempfile::tempdir().unwrap();
        let tricky = dir.path().join("dir %?# space");
        fs::create_dir(&tricky).unwrap();
        fs::set_permissions(&tricky, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
        let db = tricky.join(DATABASE);
        let uri = immutable_uri(&db).unwrap();
        assert!(uri.starts_with("file://"));
        assert!(uri.ends_with("?immutable=1"));
        assert!(uri.contains("%25%3F%23"));

        let conn = Connection::open(&db).unwrap();
        enter_wal(&conn).unwrap();
        create(&conn).unwrap();
        conn.close().unwrap();
        fs::set_permissions(&db, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
        assert!(!tricky.join(format!("{DATABASE}-wal")).exists());
        assert!(!tricky.join(format!("{DATABASE}-shm")).exists());

        let opened = open_immutable(&tricky).unwrap();
        assert!(matches!(opened, ImmutableOpen::Open(_)));
        assert!(!tricky.join(format!("{DATABASE}-wal")).exists());
        assert!(!tricky.join(format!("{DATABASE}-shm")).exists());
    }
}
