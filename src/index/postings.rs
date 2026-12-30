use super::hooks;
use crate::{Error, Result};
use rusqlite::Connection;

const STRUCTURE_ROW: i64 = 10;
const STRUCTURE_V2: [u8; 4] = [0xFF, 0, 0, 1];
const MERGE_PAGES: i64 = 4000;
/// FTS5's default for the segments that a positive merge needs.
const USERMERGE: u64 = 4;
const SEGMENT_SHIFT: u32 = 37;
const DOCLIST_INDEX: i64 = 1 << 36;
const FIRST_TOMBSTONE: i64 = 1 << (16 + SEGMENT_SHIFT);
const LARGEST_DOCUMENT: usize = 1 << 33;
const WORDS: usize = 1024;
const PAGES_PER_CHECK: usize = 1024;

#[derive(Debug, Default, PartialEq, Eq)]
struct Segments {
    count: u64,
    tombstone_pages: u64,
    tracks_deletes: bool,
    merging: u64,
    outside_merge: u64,
}

impl Segments {
    /// A deleted row keeps its postings only in a segment that still has tombstone pages.
    const fn settled(&self) -> bool {
        self.tombstone_pages == 0 && (self.tracks_deletes || self.count <= 1)
    }

    /// Whether finishing the unfinished merge would also remove every deleted row.
    const fn goes_on(&self) -> bool {
        self.merging > 0 && self.outside_merge == 0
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
    let v2 = record.strip_prefix(&STRUCTURE_V2);
    let (mut bytes, fields) = v2.map_or((record, 3), |rest| (rest, 8));
    let levels = varint(&mut bytes)?;
    let count = varint(&mut bytes)?;
    varint(&mut bytes)?;
    let mut found = Segments {
        tracks_deletes: v2.is_some(),
        ..Segments::default()
    };
    for _ in 0..levels {
        let merging = varint(&mut bytes)?;
        found.merging = found.merging.max(merging);
        for position in 0..varint(&mut bytes)? {
            let segment = (0..fields)
                .map(|_| varint(&mut bytes))
                .collect::<Option<Vec<_>>>()?;
            found.count += 1;
            let tombstone_pages = segment.get(5).copied().unwrap_or_default();
            found.tombstone_pages += tombstone_pages;
            if position >= merging {
                found.outside_merge += tombstone_pages;
            }
        }
    }
    (bytes.is_empty() && found.count == count).then_some(found)
}

/// Every write to the full-text index changes this record.
pub(super) fn structure(connection: &Connection) -> Result<Vec<u8>> {
    Ok(connection.query_row(
        "SELECT block FROM search_fts_data WHERE id=?1",
        [STRUCTURE_ROW],
        |row| row.get(0),
    )?)
}

pub(super) fn holds_deleted(connection: &Connection) -> Result<bool> {
    decode(&structure(connection)?)
        .map(|segments| !segments.settled())
        .ok_or(Error::ExclusionsRemain)
}

fn merge(connection: &Connection, pages: i64) -> Result<()> {
    connection.execute(
        "INSERT INTO search_fts(search_fts,rank) VALUES('merge',?1)",
        [pages],
    )?;
    Ok(())
}

pub(super) fn part_pages() -> i64 {
    hooks::number("SLIMETRAIL_TEST_MERGE_PAGES").map_or(MERGE_PAGES, u64::cast_signed)
}

/// FTS5 may not go on with a merge of so few segments once a writer has added others.
pub(super) fn needs_quiet(connection: &Connection) -> Result<bool> {
    Ok(decode(&structure(connection)?)
        .is_some_and(|segments| (1..USERMERGE).contains(&segments.merging)))
}

/// Commits one part of the merge and returns whether deleted rows made it begin a new pass over the
/// whole index. FTS5 keeps the position in its structure record, so any later process goes on from
/// there.
pub(super) fn merge_on(connection: &Connection, pages: i64) -> Result<bool> {
    let before = structure(connection)?;
    let goes_on = decode(&before).is_some_and(|segments| segments.goes_on());
    // A negative number starts over once another process has added a segment.
    if goes_on {
        merge(connection, pages)?;
        if structure(connection)? != before {
            return Ok(false);
        }
    }
    merge(connection, -pages)?;
    if structure(connection)? == before {
        return Err(Error::ExclusionsRemain);
    }
    Ok(!goes_on)
}

pub(super) fn check_docsize(connection: &Connection) -> Result<()> {
    if holds_deleted(connection)? {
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

/// The stored document ids, in blocks that exist only where there are documents.
#[derive(Default)]
struct Documents(Vec<Option<Box<[u64; WORDS]>>>);

impl Documents {
    fn load(connection: &Connection) -> Result<Self> {
        let mut found = Self::default();
        let mut statement = connection.prepare("SELECT document_id FROM search_documents")?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            let id: i64 = row.get(0)?;
            let id = usize::try_from(id)
                .ok()
                .filter(|&id| id <= LARGEST_DOCUMENT)
                .ok_or(Error::ExclusionsRemain)?;
            let block = id / (64 * WORDS);
            if found.0.len() <= block {
                found.0.resize_with(block + 1, || None);
            }
            found.0[block].get_or_insert_with(|| Box::new([0; WORDS]))[id / 64 % WORDS] |=
                1 << (id % 64);
        }
        Ok(found)
    }

    fn holds(&self, id: u64) -> bool {
        let Ok(id) = usize::try_from(id) else {
            return false;
        };
        self.0
            .get(id / (64 * WORDS))
            .and_then(Option::as_ref)
            .is_some_and(|block| block[id / 64 % WORDS] >> (id % 64) & 1 == 1)
    }
}

/// Walks the rows of one segment's leaf pages without reading the positions in between.
#[derive(Default)]
struct Leaves {
    page: i64,
    positions_left: usize,
    after_term: bool,
    row: u64,
}

impl Leaves {
    /// Returns whether every row on the page is stored, or `None` for a page that does not add up.
    fn stored(&mut self, block: &[u8], documents: &Documents) -> Option<bool> {
        let offset = |at: usize| {
            let bytes = block.get(at..at + 2)?;
            Some(usize::from(u16::from_be_bytes([bytes[0], bytes[1]])))
        };
        let (first_row, end) = (offset(0)?, offset(2)?);
        let page = block.get(..end)?;
        let mut footer = block.get(end..)?;
        let mut term = 0;
        let mut next_term = |term: &mut usize| -> Option<bool> {
            if footer.is_empty() {
                return Some(false);
            }
            *term = term.checked_add(usize::try_from(varint(&mut footer)?).ok()?)?;
            Some(true)
        };
        let mut has_term = next_term(&mut term)?;
        let mut first_term = true;
        let mut rest = page.get(4..)?;
        loop {
            let skipped = self.positions_left.min(rest.len());
            rest = &rest[skipped..];
            self.positions_left -= skipped;
            if rest.is_empty() {
                return (!has_term).then_some(true);
            }
            let at = end - rest.len();
            if has_term && at == term {
                if self.after_term {
                    return None;
                }
                if !first_term {
                    varint(&mut rest)?;
                }
                let length = usize::try_from(varint(&mut rest)?).ok()?;
                rest = rest.get(length..)?;
                has_term = next_term(&mut term)?;
                first_term = false;
                self.after_term = true;
                continue;
            }
            if has_term && at > term {
                return None;
            }
            let value = varint(&mut rest)?;
            self.row = if self.after_term || at == first_row {
                value
            } else {
                self.row.wrapping_add(value)
            };
            self.after_term = false;
            self.positions_left = usize::try_from(varint(&mut rest)? >> 1).ok()?;
            if !documents.holds(self.row) {
                return Some(false);
            }
        }
    }

    const fn finished(&self) -> bool {
        self.positions_left == 0 && !self.after_term
    }
}

/// Checks that every posting belongs to a stored document. `go_on` is asked between pages.
pub(super) fn check(connection: &Connection, go_on: &dyn Fn() -> Result<()>) -> Result<()> {
    let documents = Documents::load(connection)?;
    let mut statement = connection.prepare(
        "SELECT id,block FROM search_fts_data WHERE id>=?1 AND id<?2 AND id&?3=0 ORDER BY id",
    )?;
    let mut rows = statement.query([1 << SEGMENT_SHIFT, FIRST_TOMBSTONE, DOCLIST_INDEX])?;
    let mut leaves = Leaves::default();
    let mut read = 0_usize;
    while let Some(row) = rows.next()? {
        let page: i64 = row.get(0)?;
        if page != leaves.page + 1 {
            if !leaves.finished() || page >> SEGMENT_SHIFT == leaves.page >> SEGMENT_SHIFT {
                return Err(Error::ExclusionsRemain);
            }
            leaves = Leaves::default();
        }
        leaves.page = page;
        let block = row.get_ref(1)?.as_blob().map_err(rusqlite::Error::from)?;
        if leaves.stored(block, &documents) != Some(true) {
            return Err(Error::ExclusionsRemain);
        }
        read += 1;
        if read.is_multiple_of(PAGES_PER_CHECK) {
            go_on()?;
        }
    }
    if !leaves.finished() || holds_deleted(connection)? {
        return Err(Error::ExclusionsRemain);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check_with_vocabulary(connection: &Connection) -> Result<()> {
        connection.execute_batch(
            "CREATE VIRTUAL TABLE temp.postings USING fts5vocab(main,search_fts,instance)",
        )?;
        let orphaned: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM temp.postings WHERE doc NOT IN (SELECT document_id FROM main.search_documents))",
            [],
            |row| row.get(0),
        )?;
        connection.execute_batch("DROP TABLE temp.postings")?;
        if orphaned || holds_deleted(connection)? {
            return Err(Error::ExclusionsRemain);
        }
        Ok(())
    }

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
        assert!(!read(&[deleted]).settled() && read(&[plain, plain]).settled());
        let expected = Segments {
            count: 2,
            tombstone_pages: 3,
            tracks_deletes: true,
            merging: 0,
            outside_merge: 3,
        };
        assert_eq!(read(&[plain, deleted]), expected);
    }

    #[test]
    fn a_merge_goes_on_only_if_it_reaches_every_deleted_row() {
        let plain = [1, 1, 9, 1, 4, 0, 0, 40];
        let deleted = [2, 1, 9, 5, 8, 3, 2, 40];
        let goes_on =
            |segments: &[[u8; 8]], merging| decode(&record(segments, merging)).unwrap().goes_on();
        assert!(goes_on(&[plain, deleted], 2) && goes_on(&[deleted, plain], 1));
        assert!(!goes_on(&[plain, deleted], 1) && !goes_on(&[deleted], 0));
    }

    #[test]
    fn a_record_that_does_not_add_up_is_not_read() {
        let whole = record(&[[1, 1, 9, 1, 4, 0, 0, 40]], 0);
        assert_eq!(decode(&whole[..whole.len() - 1]), None);
        assert_eq!(decode(&[whole.as_slice(), &[0]].concat()), None);
        assert_eq!(decode(&whole[..3]), None);
    }

    fn store() -> Connection {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "CREATE TABLE search_documents(document_id INTEGER PRIMARY KEY);
                CREATE VIRTUAL TABLE search_fts USING fts5(folded,content='',contentless_delete=1,tokenize='trigram case_sensitive 1',detail=full);
                CREATE TRIGGER documents_delete AFTER DELETE ON search_documents BEGIN DELETE FROM search_fts WHERE rowid=old.document_id; END;",
            )
            .unwrap();
        connection
    }

    fn add(connection: &Connection, text: &str) -> i64 {
        connection
            .execute("INSERT INTO search_documents DEFAULT VALUES", [])
            .unwrap();
        let id = connection.last_insert_rowid();
        connection
            .execute(
                "INSERT INTO search_fts(rowid,folded) VALUES(?1,?2)",
                (id, text),
            )
            .unwrap();
        id
    }

    fn delete(connection: &Connection, id: i64) {
        connection
            .execute("DELETE FROM search_documents WHERE document_id=?1", [id])
            .unwrap();
    }

    fn merge(connection: &Connection) {
        while holds_deleted(connection).unwrap() {
            merge_on(connection, MERGE_PAGES).unwrap();
        }
    }

    fn small_pages(connection: &Connection) {
        super::merge(connection, 1).unwrap();
        connection
            .execute(
                "INSERT INTO search_fts(search_fts,rank) VALUES('pgsz',64)",
                [],
            )
            .unwrap();
    }

    #[test]
    fn an_unfinished_merge_goes_on_after_another_process_adds_text() {
        let connection = store();
        small_pages(&connection);
        for n in 0..200_u32 {
            add(&connection, &format!("{:x}", n.wrapping_mul(2_654_435_761)));
        }
        delete(&connection, add(&connection, "listed"));
        super::merge(&connection, -2).unwrap();
        assert!(decode(&structure(&connection).unwrap()).unwrap().merging > 0);
        let mut passes = 0;
        for part in 0.. {
            if !holds_deleted(&connection).unwrap() {
                break;
            }
            assert!(part < 2000);
            add(&connection, "new");
            passes += u32::from(merge_on(&connection, 2).unwrap());
        }
        assert_eq!(passes, 0);
        checked(&connection).unwrap();
    }

    #[test]
    fn a_small_merge_that_starts_over_is_no_new_pass() {
        // An index that was merged before has its segments above the level of new ones.
        let connection = filled((0..30).map(|n| format!("kept {n}")));
        add(&connection, &"segment ".repeat(100));
        super::merge(&connection, -1000).unwrap();
        add(&connection, "kept too");
        delete(&connection, 1);
        super::merge(&connection, -1).unwrap();
        let begun = structure(&connection).unwrap();
        assert!(decode(&begun).unwrap().goes_on());
        add(&connection, "new");
        add(&connection, "newer");
        let grown = structure(&connection).unwrap();
        super::merge(&connection, 1).unwrap();
        assert_eq!(structure(&connection).unwrap(), grown);
        assert!(!merge_on(&connection, 1).unwrap());
    }

    #[test]
    fn a_merge_of_fewer_than_four_segments_needs_quiet() {
        let needs = |segments: usize| {
            let connection = filled(std::iter::once("deleted".into()));
            for n in 1..segments {
                add(&connection, &"segment ".repeat(100 * n));
            }
            delete(&connection, 1);
            super::merge(&connection, -1).unwrap();
            needs_quiet(&connection).unwrap()
        };
        assert_eq!([2, 3, 4, 5].map(needs), [true, true, false, false]);
    }

    #[test]
    fn documents_are_found_across_gaps() {
        let connection = store();
        for id in [1, 63, 64, 65_535, 65_536, 5_000_000] {
            connection
                .execute("INSERT INTO search_documents VALUES(?1)", [id])
                .unwrap();
        }
        let documents = Documents::load(&connection).unwrap();
        let held: Vec<u64> = [
            0,
            1,
            2,
            63,
            64,
            65,
            65_535,
            65_536,
            4_999_999,
            5_000_000,
            u64::MAX,
        ]
        .into_iter()
        .filter(|&id| documents.holds(id))
        .collect();
        assert_eq!(held, [1, 63, 64, 65_535, 65_536, 5_000_000]);
    }

    fn checked(connection: &Connection) -> Result<()> {
        check(connection, &|| Ok(()))
    }

    #[test]
    fn deleted_postings_are_refused_until_they_are_merged_away() {
        let connection = store();
        add(&connection, "one");
        delete(&connection, add(&connection, "two"));
        assert!(matches!(checked(&connection), Err(Error::ExclusionsRemain)));
        assert!(matches!(
            check_docsize(&connection),
            Err(Error::ExclusionsRemain)
        ));
        merge(&connection);
        checked(&connection).unwrap();
        check_docsize(&connection).unwrap();
    }

    #[test]
    fn a_row_of_no_document_is_refused_even_without_postings() {
        let connection = store();
        connection
            .execute("INSERT INTO search_fts(rowid,folded) VALUES(3,'ab')", [])
            .unwrap();
        assert!(matches!(
            check_docsize(&connection),
            Err(Error::ExclusionsRemain)
        ));
    }

    #[test]
    fn postings_are_refused_when_their_size_row_is_lost() {
        let connection = store();
        add(&connection, "kept");
        let lost = add(&connection, "stray");
        connection
            .execute_batch(&format!(
                "DELETE FROM search_fts_docsize WHERE id={lost}; DELETE FROM search_documents WHERE document_id={lost};"
            ))
            .unwrap();
        check_docsize(&connection).unwrap();
        assert!(matches!(checked(&connection), Err(Error::ExclusionsRemain)));
    }

    fn count(connection: &Connection, pages: &str) -> i64 {
        connection
            .query_row(
                &format!("SELECT count(*) FROM search_fts_data WHERE id>=(1<<37) AND id<(1<<53) AND {pages}"),
                [],
                |row| row.get(0),
            )
            .unwrap()
    }

    /// First and last page of each segment, as the structure record gives them.
    fn pages(connection: &Connection) -> Vec<(u64, u64)> {
        let record = structure(connection).unwrap();
        let mut bytes = &record[8..];
        let mut number = || varint(&mut bytes).unwrap();
        let (levels, _, _) = (number(), number(), number());
        let mut found = Vec::new();
        for _ in 0..levels {
            number();
            for _ in 0..number() {
                let segment: Vec<_> = (0..8).map(|_| number()).collect();
                found.push((segment[1], segment[2]));
            }
        }
        found
    }

    fn filled(texts: impl Iterator<Item = String>) -> Connection {
        let connection = store();
        small_pages(&connection);
        connection
            .execute(
                "INSERT INTO search_fts(search_fts,rank) VALUES('automerge',0)",
                [],
            )
            .unwrap();
        connection.execute_batch("BEGIN").unwrap();
        texts.for_each(|text| {
            add(&connection, &text);
        });
        connection.execute_batch("COMMIT").unwrap();
        connection
    }

    #[test]
    fn a_posting_list_over_several_pages_is_accepted() {
        let connection = filled(std::iter::once("abcd".repeat(200)));
        let continued = count(
            &connection,
            "id&(1<<36)=0 AND hex(substr(block,3,2))=printf('%04X',length(block))",
        );
        assert!(continued > 2, "{continued}");
        checked(&connection).unwrap();
    }

    #[test]
    fn doclist_index_pages_are_accepted() {
        let connection = filled((0..400).map(|_| "same".into()));
        assert!(count(&connection, "id&(1<<36)!=0") > 0);
        checked(&connection).unwrap();
    }

    #[test]
    fn an_unfinished_merge_without_deleted_rows_is_accepted() {
        let connection =
            filled((0..40_u32).map(|n| format!("{:x}", n.wrapping_mul(2_654_435_761))));
        add(&connection, "0");
        add(&connection, "000");
        let (mut trimmed, mut emptied) = (false, false);
        super::merge(&connection, -1).unwrap();
        while decode(&structure(&connection).unwrap()).unwrap().merging > 0 {
            trimmed |= pages(&connection).iter().any(|&(first, _)| first > 1);
            emptied |= pages(&connection).contains(&(0, 0));
            checked(&connection).unwrap();
            super::merge(&connection, 1).unwrap();
        }
        assert!(trimmed && emptied, "{trimmed} {emptied}");
        checked(&connection).unwrap();
    }

    #[test]
    fn a_page_of_no_segment_is_refused_where_the_vocabulary_table_misses_it() {
        let connection = store();
        add(&connection, "kept");
        let deleted = add(&connection, "deleted");
        connection
            .execute(
                "INSERT INTO search_fts_data(id,block) SELECT id+(900<<37),block FROM search_fts_data WHERE id>=(1<<37)",
                [],
            )
            .unwrap();
        delete(&connection, deleted);
        merge(&connection);
        check_with_vocabulary(&connection).unwrap();
        assert!(matches!(checked(&connection), Err(Error::ExclusionsRemain)));
    }

    #[test]
    fn a_damaged_page_is_refused() {
        let connection = store();
        add(&connection, &"damaged page ".repeat(2000));
        checked(&connection).unwrap();
        connection
            .execute(
                "UPDATE search_fts_data SET block=substr(block,1,length(block)-9) WHERE id=(SELECT max(id) FROM search_fts_data)",
                [],
            )
            .unwrap();
        assert!(matches!(checked(&connection), Err(Error::ExclusionsRemain)));
    }

    #[test]
    fn the_check_stops_when_it_is_told_to() {
        let connection = store();
        connection
            .execute(
                "INSERT INTO search_fts(search_fts,rank) VALUES('pgsz',32)",
                [],
            )
            .unwrap();
        for n in 0..600_u32 {
            add(&connection, &format!("{:x}", n.wrapping_mul(2_654_435_761)));
        }
        let stopped = check(&connection, &|| Err(Error::ExclusionsUnfinished));
        assert!(matches!(stopped, Err(Error::ExclusionsUnfinished)));
    }

    /// Runs a repeatable mix of inserts, deletes, stopped merges and rolled back ones. After each step
    /// it compares with SQLite's own reading of the postings, and with what the structure record says
    /// about deleted rows.
    #[test]
    fn the_check_agrees_with_the_vocabulary_table() {
        let mut refused = 0;
        let mut accepted = 0;
        for seed in 1..=24_u64 {
            let connection = store();
            let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15);
            let mut next = |below: u64| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state % below
            };
            let page_size = [40, 200, 4050][usize::try_from(seed % 3).unwrap()];
            connection
                .execute(
                    "INSERT INTO search_fts(search_fts,rank) VALUES('pgsz',?1)",
                    [page_size],
                )
                .unwrap();
            let mut ids = Vec::new();
            for _ in 0..25 {
                connection.execute_batch("BEGIN").unwrap();
                for _ in 0..=next(6) {
                    let words = [0, 1, 7, 300][usize::try_from(next(4)).unwrap()];
                    let width = [4, 12, 40][usize::try_from(next(3)).unwrap()];
                    let text: Vec<_> = (0..words)
                        .map(|_| format!("{:x}", next(1 << width)))
                        .collect();
                    ids.push(add(&connection, &text.join(" ")));
                }
                connection.execute_batch("COMMIT").unwrap();
                for _ in 0..next(4) {
                    let at = usize::try_from(next(ids.len() as u64)).unwrap();
                    delete(&connection, ids.swap_remove(at));
                    if ids.is_empty() {
                        break;
                    }
                }
                if next(2) == 0 {
                    merge(&connection);
                } else {
                    let pages = i64::try_from(next(5) + 1).unwrap();
                    let pages = if next(2) == 0 { pages } else { -pages };
                    let undone = next(3) == 0;
                    connection.execute_batch("SAVEPOINT part").unwrap();
                    super::merge(&connection, pages).unwrap();
                    if undone {
                        connection.execute_batch("ROLLBACK TO part").unwrap();
                    }
                    connection.execute_batch("RELEASE part").unwrap();
                }
                if next(5) == 0 && !ids.is_empty() {
                    connection
                        .execute_batch(&format!(
                            "SAVEPOINT stray; DROP TRIGGER documents_delete; DELETE FROM search_documents WHERE document_id={};",
                            ids[0]
                        ))
                        .unwrap();
                    assert_eq!(
                        checked(&connection).is_ok(),
                        check_with_vocabulary(&connection).is_ok()
                    );
                    connection
                        .execute_batch("ROLLBACK TO stray; RELEASE stray")
                        .unwrap();
                }
                let ok = checked(&connection).is_ok();
                assert_eq!(
                    ok,
                    check_with_vocabulary(&connection).is_ok(),
                    "seed {seed}"
                );
                assert_eq!(ok, !holds_deleted(&connection).unwrap(), "seed {seed}");
                accepted += u32::from(ok);
                refused += u32::from(!ok);
            }
        }
        assert!(accepted > 50 && refused > 50, "{accepted} {refused}");
    }
}
