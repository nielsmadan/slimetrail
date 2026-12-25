use super::value::fingerprint;
use crate::hex::hex;
use crate::{
    Agent, CachedSource, DiscoveryCache, Error, Fingerprint, PrivateSnapshot, RawSession, Result,
    SessionKey, SourceState, exclude::Guard,
};
use rusqlite::{Connection, OpenFlags, Row, types::ValueRef};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::{
    fs::{self, File},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Arc,
};

pub fn dependencies(database: &Path) -> Vec<PathBuf> {
    ["", "-wal", "-shm", "-journal"]
        .map(|suffix| {
            let mut path = database.as_os_str().to_owned();
            path.push(suffix);
            PathBuf::from(path)
        })
        .into()
}

fn io(path: &Path, source: std::io::Error) -> Error {
    Error::Io {
        path: path.into(),
        source,
    }
}

fn stamp(meta: &fs::Metadata) -> [i128; 7] {
    [
        meta.dev().into(),
        meta.ino().into(),
        meta.len().into(),
        meta.mtime().into(),
        meta.mtime_nsec().into(),
        meta.ctime().into(),
        meta.ctime_nsec().into(),
    ]
}

fn regular(path: &Path) -> Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_file() => Ok(Some(m)),
        Ok(_) => Err(Error::InvalidArgument(
            "SQLite dependency is not a regular file".into(),
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io(path, e)),
    }
}

struct Captured {
    path: PathBuf,
    file: Option<File>,
    stamp: Option<[i128; 7]>,
}

fn capture(path: &Path) -> Result<Captured> {
    let before = regular(path)?.map(|m| stamp(&m));
    let file = if before.is_some() {
        let file = File::open(path).map_err(|e| io(path, e))?;
        let meta = file.metadata().map_err(|e| io(path, e))?;
        if !meta.is_file() || Some(stamp(&meta)) != before {
            return Err(Error::InvalidArgument(
                "SQLite source changed during capture".into(),
            ));
        }
        Some(file)
    } else {
        None
    };
    Ok(Captured {
        path: path.into(),
        file,
        stamp: before,
    })
}

fn unchanged(captured: &Captured) -> Result<bool> {
    let path = regular(&captured.path)?.map(|m| stamp(&m));
    let handle = captured
        .file
        .as_ref()
        .map(|f| f.metadata().map(|m| stamp(&m)))
        .transpose()
        .map_err(|e| io(&captured.path, e))?;
    Ok(path == captured.stamp && handle == captured.stamp)
}

fn copy_captured(source: &Path, target: &Path, length: u64) -> Result<()> {
    let count = fs::copy(source, target).map_err(|e| io(target, e))?;
    fs::set_permissions(target, fs::Permissions::from_mode(0o600)).map_err(|e| io(target, e))?;
    if count != length {
        return Err(Error::InvalidArgument(
            "SQLite source changed during copy".into(),
        ));
    }
    Ok(())
}

fn attempt(
    database: &Path,
    staging: Option<&Path>,
    copied: &mut dyn FnMut() -> Result<()>,
) -> Result<(Arc<PrivateSnapshot>, Fingerprint)> {
    let paths = dependencies(database);
    let before = fingerprint(&paths)?;
    let captured = paths
        .iter()
        .map(|p| capture(p))
        .collect::<Result<Vec<_>>>()?;
    if captured[0].file.is_none() {
        return Err(Error::InvalidArgument("SQLite database is missing".into()));
    }
    if captured[3].stamp.is_some_and(|s| s[2] != 0) {
        return Err(Error::InvalidArgument(
            "SQLite rollback journal requires recovery".into(),
        ));
    }
    if fingerprint(&paths)? != before {
        return Err(Error::InvalidArgument(
            "SQLite source changed during capture".into(),
        ));
    }
    let mut builder = tempfile::Builder::new();
    builder.prefix("slimetrail-snapshot-");
    let directory = staging
        .map_or_else(|| builder.tempdir(), |staging| builder.tempdir_in(staging))
        .map_err(|e| io(database, e))?;
    fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700))
        .map_err(|e| io(directory.path(), e))?;
    let private_db = directory.path().join("snapshot.db");
    let destinations = dependencies(&private_db);
    for (source, target) in captured.iter().zip(&destinations).take(2) {
        if let (Some(_), Some(meta)) = (&source.file, source.stamp) {
            let length = u64::try_from(meta[2])
                .map_err(|_| Error::InvalidArgument("SQLite file is too large".into()))?;
            copy_captured(&source.path, target, length)?;
        }
    }
    copied()?;
    let after = captured.iter().map(unchanged).collect::<Result<Vec<_>>>()?;
    if after.iter().any(|same| !same) || fingerprint(&paths)? != before {
        return Err(Error::InvalidArgument(
            "SQLite source changed during copy".into(),
        ));
    }
    Ok((
        Arc::new(PrivateSnapshot {
            directory,
            database: private_db,
        }),
        before,
    ))
}

fn snapshot_with(
    database: &Path,
    copied: &mut dyn FnMut() -> Result<()>,
) -> Result<(Arc<PrivateSnapshot>, Fingerprint)> {
    attempt(database, None, copied).or_else(|_| attempt(database, None, copied))
}

pub fn snapshot(database: &Path) -> Result<(Arc<PrivateSnapshot>, Fingerprint)> {
    snapshot_with(database, &mut || Ok(()))
}

pub fn snapshot_in(database: &Path, staging: &Path) -> Result<(Arc<PrivateSnapshot>, Fingerprint)> {
    let metadata = fs::symlink_metadata(staging).map_err(|e| io(staging, e))?;
    if !metadata.is_dir() || metadata.permissions().mode() & 0o777 != 0o700 {
        return Err(Error::InvalidArgument(
            "snapshot staging must be a private directory".into(),
        ));
    }
    attempt(database, Some(staging), &mut || Ok(()))
        .or_else(|_| attempt(database, Some(staging), &mut || Ok(())))
}

pub(crate) fn snapshot_at(
    database: &Path,
    staging: Option<&Path>,
) -> Result<(Arc<PrivateSnapshot>, Fingerprint)> {
    staging.map_or_else(
        || snapshot(database),
        |staging| snapshot_in(database, staging),
    )
}

pub fn open(snapshot: &PrivateSnapshot) -> Result<Connection> {
    let connection = Connection::open_with_flags(
        &snapshot.database,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    connection.busy_timeout(std::time::Duration::from_millis(100))?;
    connection.execute_batch(
        "PRAGMA trusted_schema=OFF; SELECT count(*) FROM sqlite_schema; PRAGMA query_only=ON;",
    )?;
    for path in dependencies(&snapshot.database) {
        if path.exists() {
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600))
                .map_err(|e| io(&path, e))?;
        }
    }
    Ok(connection)
}

pub(crate) fn columns(connection: &Connection, table: &str) -> Result<BTreeSet<String>> {
    Ok(connection
        .prepare("SELECT name FROM pragma_table_info(?)")?
        .query_map([table], |row| row.get(0))?
        .collect::<std::result::Result<_, _>>()?)
}

pub(crate) fn table_exists(connection: &Connection, table: &str) -> Result<bool> {
    Ok(connection.query_row(
        "SELECT count(*) FROM sqlite_schema WHERE type='table' AND name=?",
        [table],
        |row| row.get::<_, i64>(0),
    )? != 0)
}

pub(crate) fn optional(columns: &BTreeSet<String>, name: &str) -> String {
    if columns.contains(name) {
        name.into()
    } else {
        "NULL".into()
    }
}

pub(crate) fn require(columns: &BTreeSet<String>, names: &[&str], label: &str) -> Result<()> {
    if names.iter().all(|name| columns.contains(*name)) {
        Ok(())
    } else {
        Err(Error::InvalidArgument(format!(
            "{label} has an unsupported schema"
        )))
    }
}

pub(crate) fn key_value(value: ValueRef<'_>) -> Value {
    match value {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(number) => number.into(),
        ValueRef::Real(number) => {
            serde_json::Number::from_f64(number).map_or(Value::Null, Value::Number)
        }
        ValueRef::Text(text) => String::from_utf8_lossy(text).into(),
        ValueRef::Blob(blob) => json!({ "blob": hex(Sha256::digest(blob)) }),
    }
}

fn hash_bytes(hasher: &mut Sha256, tag: u8, bytes: &[u8]) {
    hasher.update([tag]);
    hasher.update((bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

pub(crate) fn hash_row(hasher: &mut Sha256, tag: u8, row: &Row<'_>, count: usize) -> Result<()> {
    hasher.update([tag]);
    for column in 0..count {
        match row.get_ref(column)? {
            ValueRef::Null => hasher.update([0]),
            ValueRef::Integer(number) => {
                hasher.update([1]);
                hasher.update(number.to_le_bytes());
            }
            ValueRef::Real(number) => {
                hasher.update([2]);
                hasher.update(number.to_bits().to_le_bytes());
            }
            ValueRef::Text(bytes) => hash_bytes(hasher, 3, bytes),
            ValueRef::Blob(bytes) => hash_bytes(hasher, 4, bytes),
        }
    }
    Ok(())
}

pub(crate) fn hash_full_row(hasher: &mut Sha256, tag: u8, row: &Row<'_>) -> Result<()> {
    hash_row(hasher, tag, row, row.as_ref().column_count())
}

pub(crate) fn source_name(path: &Path, id: &str) -> String {
    format!("{}#session={id}", path.to_string_lossy())
}

pub(crate) fn change_fingerprint(key: &Value) -> Result<Fingerprint> {
    Ok(Fingerprint {
        signature: hex(Sha256::digest(serde_json::to_string(key)?)),
        title_mark: None,
    })
}

pub(crate) fn snapshot_for(
    raw: &RawSession,
    staging: Option<&Path>,
    label: &str,
) -> Result<Arc<PrivateSnapshot>> {
    Ok(match &raw.snapshot {
        Some(snapshot) => Arc::clone(snapshot),
        None => {
            snapshot_at(
                raw.dependencies.first().ok_or_else(|| {
                    Error::InvalidArgument(format!("{label} source has no database dependency"))
                })?,
                staging,
            )?
            .0
        }
    })
}

pub(crate) fn cached_source<'a>(
    previous: &'a DiscoveryCache,
    path: &Path,
    agent: Agent,
    id: &str,
    dependencies: &[PathBuf],
    fingerprint: &Fingerprint,
) -> Option<&'a CachedSource> {
    previous
        .by_source
        .get(&source_name(path, id))
        .filter(|cached| {
            cached.key.agent == agent
                && cached.key.id == id
                && cached.dependencies == dependencies
                && cached.fingerprint == *fingerprint
        })
}

pub(crate) fn row_values(row: &Row<'_>) -> std::result::Result<Vec<Value>, rusqlite::Error> {
    (1..row.as_ref().column_count())
        .map(|column| row.get_ref(column).map(key_value))
        .collect::<std::result::Result<Vec<_>, _>>()
}

pub(crate) fn unlisted(column: &str) -> String {
    format!("({column} IS NULL OR {column} NOT IN (SELECT value FROM json_each(?1)))")
}

pub(crate) fn lists_rows(
    connection: &Connection,
    table: &str,
    column: &str,
    guard: &Guard,
    agent: Agent,
) -> Result<bool> {
    let ids = connection
        .prepare(&format!(
            "SELECT DISTINCT {column} FROM {table} WHERE {column} IN (SELECT value FROM json_each(?1))"
        ))?
        .query_map([guard.ids(agent)], |row| row.get(0))?
        .collect::<std::result::Result<Vec<String>, _>>()?;
    Ok(ids
        .iter()
        .fold(false, |listed, id| guard.lists_id(agent, id) | listed))
}

pub(crate) fn aggregates(
    connection: &Connection,
    sql: &str,
    hidden: &str,
) -> Result<BTreeMap<String, Value>> {
    let mut statement = connection.prepare(sql)?;
    let mut rows = statement.query([hidden])?;
    let mut found = BTreeMap::new();
    while let Some(row) = rows.next()? {
        if let ValueRef::Text(session) = row.get_ref(0)? {
            let count = row.as_ref().column_count();
            let values = (1..count)
                .map(|column| row.get_ref(column).map(key_value))
                .collect::<std::result::Result<Vec<_>, _>>()?;
            found.insert(
                String::from_utf8_lossy(session).into_owned(),
                Value::Array(values),
            );
        }
    }
    Ok(found)
}

pub(crate) fn raw_sessions(
    found: &[(String, Fingerprint)],
    previous: &DiscoveryCache,
    agent: Agent,
    path: &Path,
    dependencies: &[PathBuf],
    snapshot: &Arc<PrivateSnapshot>,
    mut content_state: impl FnMut(&str) -> Result<SourceState>,
) -> Vec<RawSession> {
    let cached = |id: &str, fingerprint: &Fingerprint| {
        cached_source(previous, path, agent, id, dependencies, fingerprint)
    };
    found
        .iter()
        .map(|(id, fingerprint)| {
            let reusable = cached(id, fingerprint).is_some_and(|cached| {
                !previous.verify
                    || cached.state.as_ref().is_some_and(|state| {
                        content_state(id).is_ok_and(|current| current == *state)
                    })
            });
            RawSession {
                key: SessionKey {
                    agent,
                    id: id.clone(),
                },
                source: source_name(path, id),
                dependencies: dependencies.into(),
                fingerprint: fingerprint.clone(),
                snapshot: (!reusable).then(|| Arc::clone(snapshot)),
                antigravity_metadata: None,
                resume: None,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_rejects_appends_and_truncations_after_capture() {
        for append in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("source.db");
            fs::write(&path, b"original").unwrap();
            let captured = capture(&path).unwrap();
            let writer = fs::OpenOptions::new()
                .append(append)
                .write(true)
                .open(&path)
                .unwrap();
            if append {
                std::io::Write::write_all(&mut &writer, b"appended").unwrap();
            } else {
                writer.set_len(2).unwrap();
            }
            let target = dir.path().join("private.db");
            let result = copy_captured(&path, &target, 8);
            assert!(
                matches!(result, Err(Error::InvalidArgument(message)) if message == "SQLite source changed during copy")
            );
            assert_eq!(
                fs::metadata(&target).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert!(!unchanged(&captured).unwrap());
        }
    }

    #[test]
    fn a_change_after_the_copy_rejects_the_attempt() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source.db");
        let db = Connection::open(&path).unwrap();
        db.execute_batch(
            "PRAGMA journal_mode=WAL; CREATE TABLE events(value); INSERT INTO events VALUES(1);",
        )
        .unwrap();
        let result = attempt(&path, None, &mut || {
            db.execute("INSERT INTO events VALUES(2)", [])?;
            Ok(())
        });
        assert!(
            matches!(result, Err(Error::InvalidArgument(message)) if message == "SQLite source changed during copy")
        );
    }

    #[test]
    fn churn_retries_once_and_rejects_second_change() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source.db");
        let db = Connection::open(&path).unwrap();
        db.execute_batch(
            "PRAGMA journal_mode=WAL; CREATE TABLE events(value); INSERT INTO events VALUES(1);",
        )
        .unwrap();
        let mut calls = 0;
        let result = snapshot_with(&path, &mut || {
            calls += 1;
            db.execute("INSERT INTO events VALUES(?)", [calls])?;
            Ok(())
        });
        assert!(result.is_err());
        assert_eq!(calls, 2);
    }

    #[test]
    fn a_single_change_retries_with_new_content() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source.db");
        let db = Connection::open(&path).unwrap();
        db.execute_batch(
            "PRAGMA journal_mode=WAL; CREATE TABLE events(value); INSERT INTO events VALUES(1);",
        )
        .unwrap();
        let mut calls = 0;
        let (copy, _) = snapshot_with(&path, &mut || {
            calls += 1;
            if calls == 1 {
                db.execute("INSERT INTO events VALUES(2)", [])?;
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(calls, 2);
        assert_eq!(
            open(&copy)
                .unwrap()
                .query_row("SELECT count(*) FROM events", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            2
        );
    }

    #[test]
    fn journal_appearance_and_replacement_invalidate_capture() {
        for change in ["journal", "replacement", "shm"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("source.db");
            Connection::open(&path)
                .unwrap()
                .execute_batch("CREATE TABLE events(value);")
                .unwrap();
            let result = attempt(&path, None, &mut || {
                match change {
                    "journal" => fs::write(dependencies(&path)[3].clone(), b"journal").unwrap(),
                    "shm" => fs::write(dependencies(&path)[2].clone(), b"shared").unwrap(),
                    _ => {
                        let other = dir.path().join("replacement.db");
                        fs::copy(&path, &other).unwrap();
                        fs::rename(other, &path).unwrap();
                    }
                }
                Ok(())
            });
            assert!(result.is_err(), "{change}");
        }
    }
}
