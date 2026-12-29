use crate::{Error, Result};
use rusqlite::Connection;

const STRUCTURE_ROW: i64 = 10;
const STRUCTURE_V2: [u8; 4] = [0xFF, 0, 0, 1];
const MAX_MERGES: usize = 64;

#[derive(Debug, Default, PartialEq, Eq)]
struct Segments {
    count: u64,
    tombstone_pages: u64,
}

impl Segments {
    const fn settled(&self) -> bool {
        self.count <= 1 && self.tombstone_pages == 0
    }
}

fn varint(bytes: &mut &[u8]) -> Option<u64> {
    let mut value = 0;
    for position in 0..9 {
        let (&byte, rest) = bytes.split_first()?;
        *bytes = rest;
        if position == 8 {
            return Some(value << 8 | u64::from(byte));
        }
        value = value << 7 | u64::from(byte & 0x7F);
        if byte < 0x80 {
            return Some(value);
        }
    }
    None
}

/// Reads the FTS5 structure record, the only place that tells which segments hold deleted rows.
fn decode(record: &[u8]) -> Option<Segments> {
    let record = record.get(4..)?;
    let (mut bytes, fields) = record
        .strip_prefix(&STRUCTURE_V2)
        .map_or((record, 3), |rest| (rest, 8));
    let levels = varint(&mut bytes)?;
    let count = varint(&mut bytes)?;
    varint(&mut bytes)?;
    let mut found = Segments::default();
    for _ in 0..levels {
        varint(&mut bytes)?;
        for _ in 0..varint(&mut bytes)? {
            let segment = (0..fields)
                .map(|_| varint(&mut bytes))
                .collect::<Option<Vec<_>>>()?;
            found.count += 1;
            found.tombstone_pages += segment.get(5).copied().unwrap_or_default();
        }
    }
    (bytes.is_empty() && found.count == count).then_some(found)
}

fn segments(connection: &Connection) -> Result<Segments> {
    let record: Vec<u8> = connection.query_row(
        "SELECT block FROM search_fts_data WHERE id=?1",
        [STRUCTURE_ROW],
        |row| row.get(0),
    )?;
    decode(&record).ok_or(Error::ExclusionsRemain)
}

/// Deleted postings stay in the full-text segments until those are merged into one.
pub(super) fn merge(connection: &Connection) -> Result<()> {
    // One `optimize` stops early when it finds a merge that an earlier write left unfinished.
    for _ in 0..MAX_MERGES {
        connection.execute("INSERT INTO search_fts(search_fts) VALUES('optimize')", [])?;
        if segments(connection)?.settled() {
            return Ok(());
        }
    }
    Err(Error::ExclusionsRemain)
}

pub(super) fn check_docsize(connection: &Connection) -> Result<()> {
    if !segments(connection)?.settled() {
        return Err(Error::ExclusionsRemain);
    }
    let orphaned: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM search_fts_docsize WHERE id NOT IN (SELECT document_id FROM search_documents))",
        [],
        |row| row.get(0),
    )?;
    if orphaned {
        return Err(Error::ExclusionsRemain);
    }
    Ok(())
}

pub(super) fn check(connection: &Connection) -> Result<()> {
    connection.execute_batch(
        "CREATE VIRTUAL TABLE temp.postings USING fts5vocab(main,search_fts,instance)",
    )?;
    let orphaned: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM temp.postings WHERE doc NOT IN (SELECT document_id FROM main.search_documents))",
        [],
        |row| row.get(0),
    )?;
    connection.execute_batch("DROP TABLE temp.postings")?;
    if orphaned || !segments(connection)?.settled() {
        return Err(Error::ExclusionsRemain);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(segments: &[[u8; 8]], unfinished: u8) -> Vec<u8> {
        let mut bytes = vec![
            0,
            0,
            0,
            0,
            0xFF,
            0,
            0,
            1,
            1,
            segments.len().try_into().unwrap(),
        ];
        bytes.extend([0x81, 0x00, unfinished, segments.len().try_into().unwrap()]);
        bytes.extend(segments.iter().flatten());
        bytes
    }

    #[test]
    fn a_structure_record_tells_its_segments_and_deleted_rows() {
        let plain = [1, 1, 9, 1, 4, 0, 0, 40];
        let deleted = [2, 1, 9, 5, 8, 3, 2, 40];
        let read = |segments: &[[u8; 8]]| decode(&record(segments, 0)).unwrap();
        assert!(read(&[]).settled() && read(&[plain]).settled());
        assert!(!read(&[deleted]).settled() && !read(&[plain, plain]).settled());
        let expected = Segments {
            count: 2,
            tombstone_pages: 3,
        };
        assert_eq!(read(&[plain, deleted]), expected);
    }

    #[test]
    fn a_record_that_does_not_add_up_is_not_read() {
        let whole = record(&[[1, 1, 9, 1, 4, 0, 0, 40]], 0);
        assert_eq!(decode(&whole[..whole.len() - 1]), None);
        assert_eq!(decode(&[whole.as_slice(), &[0]].concat()), None);
        assert_eq!(decode(&whole[..3]), None);
    }

    #[test]
    fn deleted_postings_are_refused_until_they_are_merged_away() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "CREATE TABLE search_documents(document_id INTEGER PRIMARY KEY); INSERT INTO search_documents VALUES(1);
                CREATE VIRTUAL TABLE search_fts USING fts5(folded,content='',contentless_delete=1,tokenize='trigram');
                INSERT INTO search_fts(rowid,folded) VALUES(1,'one'),(2,'two'); DELETE FROM search_fts WHERE rowid=2;",
            )
            .unwrap();
        assert!(matches!(check(&connection), Err(Error::ExclusionsRemain)));
        assert!(matches!(
            check_docsize(&connection),
            Err(Error::ExclusionsRemain)
        ));
        merge(&connection).unwrap();
        check(&connection).unwrap();
        check_docsize(&connection).unwrap();
        connection
            .execute("INSERT INTO search_fts(rowid,folded) VALUES(3,'ab')", [])
            .unwrap();
        merge(&connection).unwrap();
        assert!(matches!(
            check_docsize(&connection),
            Err(Error::ExclusionsRemain)
        ));
        connection
            .execute("DELETE FROM search_fts WHERE rowid=3", [])
            .unwrap();
        merge(&connection).unwrap();
        check_docsize(&connection).unwrap();
        connection
            .execute("DELETE FROM search_documents", [])
            .unwrap();
        assert!(matches!(check(&connection), Err(Error::ExclusionsRemain)));
        assert!(matches!(
            check_docsize(&connection),
            Err(Error::ExclusionsRemain)
        ));
    }
}
