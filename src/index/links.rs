use super::schema;
use crate::{
    Agent, Exclusions, Result, SessionKey,
    sources::{ConversationLinks, fingerprint_paths, sqlite},
};
use rusqlite::{Connection, params};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

pub(super) struct Row {
    pub(super) namespace: String,
    pub(super) database: String,
    pub(super) id: String,
    /// `None` if they cannot be read or are not those of the other columns.
    pub(super) links: Option<ConversationLinks>,
}

impl Row {
    fn stored(namespace: String, database: String, id: String, links: &str) -> Self {
        let links = serde_json::from_str::<ConversationLinks>(links)
            .ok()
            .filter(|links| {
                links.key == conversation(id.clone())
                    && links.database == Path::new(&database)
                    && [&links.parent, &links.root]
                        .into_iter()
                        .flatten()
                        .all(|key| key.agent == Agent::Antigravity)
            });
        Self {
            namespace,
            database,
            id,
            links,
        }
    }

    /// `None` for a path that JSON cannot hold.
    pub(super) fn new(namespace: &str, links: ConversationLinks) -> Option<Self> {
        Some(Self {
            namespace: namespace.into(),
            database: links.database.to_str()?.into(),
            id: links.key.id.clone(),
            links: Some(links),
        })
    }

    pub(super) fn key(&self) -> SessionKey {
        conversation(self.id.clone())
    }

    /// The conversation, its parent and its root.
    pub(super) fn named(&self) -> impl Iterator<Item = &SessionKey> {
        self.links
            .iter()
            .flat_map(|links| [Some(&links.key), links.parent.as_ref(), links.root.as_ref()])
            .flatten()
    }
}

pub(super) const fn conversation(id: String) -> SessionKey {
    SessionKey {
        agent: Agent::Antigravity,
        id,
    }
}

/// A condition on parameter 1, written so that SQLite searches an index if there is a namespace.
pub(super) const fn in_namespace(namespace: Option<&str>) -> &'static str {
    if namespace.is_some() {
        "namespace=?1"
    } else {
        "?1 IS NULL"
    }
}

/// Whether the database is still as it was when its links were read.
pub(super) fn current(links: &ConversationLinks) -> bool {
    fingerprint_paths(&sqlite::dependencies(&links.database))
        .is_ok_and(|now| now == links.fingerprint)
}

pub(super) fn rows(connection: &Connection, namespace: Option<&str>) -> Result<Vec<Row>> {
    if !schema::has_table(connection, "conversation_links")? {
        return Ok(Vec::new());
    }
    let chosen = in_namespace(namespace);
    Ok(connection
        .prepare(&format!(
            "SELECT namespace,database,id,links FROM conversation_links WHERE {chosen}"
        ))?
        .query_map([namespace], |row| {
            Ok(Row::stored(
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                &row.get::<_, String>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?)
}

pub(super) fn by_database(rows: Vec<Row>) -> BTreeMap<PathBuf, ConversationLinks> {
    rows.into_iter()
        .filter_map(|row| Some((row.database.into(), row.links?)))
        .collect()
}

pub(super) fn save(connection: &Connection, rows: &[Row]) -> Result<()> {
    let mut statement = connection.prepare(
        "INSERT INTO conversation_links(namespace,database,id,links) VALUES(?1,?2,?3,?4)
         ON CONFLICT(namespace,database) DO UPDATE SET id=excluded.id,links=excluded.links",
    )?;
    for row in rows {
        statement.execute(params![
            row.namespace,
            row.database,
            row.id,
            serde_json::to_string(&row.links)?
        ])?;
    }
    Ok(())
}

pub(super) fn remove<'a>(
    connection: &Connection,
    rows: impl IntoIterator<Item = [&'a str; 2]>,
) -> Result<()> {
    let mut statement =
        connection.prepare("DELETE FROM conversation_links WHERE namespace=?1 AND database=?2")?;
    for place in rows {
        statement.execute(place)?;
    }
    Ok(())
}

/// Conversations without a source row whose database is gone, by database. A source row that is kept
/// can hold text that only these links tie to a listed conversation.
pub(super) fn vanished(
    connection: &Connection,
    namespace: &str,
    present: impl Fn(&Path) -> bool,
) -> Result<BTreeMap<String, SessionKey>> {
    let unused = connection
        .prepare(
            "SELECT database,id FROM conversation_links WHERE namespace=?1 AND id NOT IN
             (SELECT id FROM sources WHERE namespace=?1 AND agent=?2)",
        )?
        .query_map([namespace, Agent::Antigravity.as_str()], |row| {
            Ok((row.get::<_, String>(0)?, conversation(row.get(1)?)))
        })?
        .collect::<rusqlite::Result<BTreeMap<_, _>>>()?;
    Ok(unused
        .into_iter()
        .filter(|(database, _)| !present(Path::new(database)))
        .collect())
}

/// The rows that clearing removes: those that cannot be read and those that name a conversation for
/// which `matching` finds list entries.
pub(super) fn removable<'a>(
    rows: impl IntoIterator<Item = &'a Row>,
    mut matching: impl FnMut(&Row, &SessionKey) -> Result<Exclusions>,
) -> Result<Vec<(&'a Row, Exclusions)>> {
    let mut found = Vec::new();
    for row in rows {
        let entries = row.named().try_fold(Exclusions::default(), |all, key| {
            Ok::<_, crate::Error>(all.union(matching(row, key)?))
        })?;
        if row.links.is_none() || !entries.is_empty() {
            found.push((row, entries));
        }
    }
    Ok(found)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn links(folder: &str, id: &str, parent: Option<&str>, root: Option<&str>) -> Value {
        let key = |id: &str| json!(conversation(id.into()));
        json!({
            "version": 1,
            "key": key(id),
            "database": format!("{folder}/{id}.db"),
            "fingerprint": {"size": 0, "mtime_ns": 0, "signature": ""},
            "parent": parent.map(key),
            "root": root.map(key),
        })
    }

    pub(in crate::index) fn row(
        folder: &str,
        id: &str,
        parent: Option<&str>,
        root: Option<&str>,
    ) -> Row {
        let links = links(folder, id, parent, root).to_string();
        let row = Row::stored("ns".into(), format!("{folder}/{id}.db"), id.into(), &links);
        assert!(row.links.is_some());
        row
    }

    fn entry(id: &str) -> Exclusions {
        Exclusions::new([conversation(id.into())].into(), []).unwrap()
    }

    fn found(row: &Row, listed: &str) -> Option<Exclusions> {
        let entry = entry(listed);
        listed_rows(std::slice::from_ref(row), &entry).pop()
    }

    fn listed_rows(rows: &[Row], entry: &Exclusions) -> Vec<Exclusions> {
        let matching = |_: &Row, key: &SessionKey| {
            Ok(if entry.lists(key) {
                entry.clone()
            } else {
                Exclusions::default()
            })
        };
        let found = removable(rows, matching).unwrap();
        found.into_iter().map(|(_, entries)| entries).collect()
    }

    #[test]
    fn a_row_is_listed_with_the_entries_for_each_conversation_it_names() {
        let row = row("/store", "leaf", Some("mid"), Some("top"));
        for named in ["leaf", "mid", "top"] {
            assert_eq!(found(&row, named), Some(entry(named)), "{named}");
        }
        assert_eq!(found(&row, "other"), None);
    }

    #[test]
    fn links_that_contradict_their_columns_are_unreadable() {
        let good = links("/store", "leaf", None, None);
        let stored = |database: &str, id: &str, links: &str| {
            Row::stored("ns".into(), database.into(), id.into(), links)
        };
        let text = good.to_string();
        assert!(stored("/store/leaf.db", "leaf", &text).links.is_some());
        let foreign = text.replace(
            "\"parent\":null",
            "\"parent\":{\"agent\":\"claude\",\"id\":\"top\"}",
        );
        assert_ne!(foreign, text);
        for (name, row) in [
            ("agent", stored("/store/leaf.db", "leaf", &foreign)),
            ("ID", stored("/store/leaf.db", "other", &text)),
            ("database", stored("/other/leaf.db", "leaf", &text)),
            ("JSON", stored("/store/leaf.db", "leaf", "{")),
        ] {
            assert!(row.links.is_none(), "{name}");
            assert_eq!(found(&row, "absent"), Some(Exclusions::default()), "{name}");
        }
    }

    #[test]
    fn a_path_that_json_cannot_hold_is_not_stored() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
        let mut links = row("/store", "leaf", None, None).links.unwrap();
        assert!(Row::new("ns", links.clone()).is_some());
        links.database = PathBuf::from(OsStr::from_bytes(b"/store/\xff.db"));
        assert!(Row::new("ns", links).is_none());
    }
}
