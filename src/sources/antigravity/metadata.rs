use crate::{
    Agent, Diagnostic, Error, PrivateSnapshot, Result, Timestamp,
    exclude::Guard,
    sources::{jsonl::records, sqlite, valid_id, value::diagnostic},
};
use rusqlite::{Connection, Row};
use serde::Serialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Read,
    path::{Path, PathBuf},
};

const MAX_METADATA_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Clone, Debug, Default)]
struct Summary {
    title: Option<String>,
    cwd: Option<PathBuf>,
    parent: Option<String>,
    count: Option<u64>,
    modified: Option<Timestamp>,
    archived: Option<bool>,
    malformed: bool,
}

#[derive(Clone, Debug, Default, Serialize)]
pub(super) struct Header {
    pub title: Option<String>,
    pub cwd: Option<PathBuf>,
    pub parent: Option<String>,
    pub count: Option<u64>,
    pub modified: Option<Timestamp>,
    pub archived: bool,
    pub status: SummaryStatus,
    pub summary_cwd: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub(super) enum SummaryStatus {
    #[default]
    Missing,
    Present,
    Malformed,
}

#[derive(Default)]
pub(super) struct Catalog {
    summaries: BTreeMap<String, Summary>,
    history: BTreeMap<String, BTreeSet<PathBuf>>,
    cache: BTreeMap<String, BTreeSet<PathBuf>>,
    pub diagnostics: Vec<Diagnostic>,
    pub advisories: Vec<Diagnostic>,
    pub excluded: bool,
}

fn bad_metadata() -> Error {
    Error::InvalidArgument("malformed Antigravity metadata".into())
}

pub(super) fn workspace_path(value: &str) -> Result<Option<PathBuf>> {
    let path = if let Some(uri) = value.strip_prefix("file://") {
        let uri = uri
            .strip_prefix("localhost")
            .filter(|path| path.starts_with('/'))
            .unwrap_or(uri);
        if !uri.starts_with('/') {
            return Ok(None);
        }
        let mut bytes = Vec::new();
        let mut remaining = uri.as_bytes().iter().copied();
        while let Some(byte) = remaining.next() {
            if byte == b'%' {
                let digit = |byte: Option<u8>| {
                    byte.and_then(|byte| char::from(byte).to_digit(16))
                        .ok_or_else(bad_metadata)
                };
                let high = digit(remaining.next())?;
                let low = digit(remaining.next())?;
                bytes.push(u8::try_from(high * 16 + low).map_err(|_| bad_metadata())?);
            } else {
                bytes.push(byte);
            }
        }
        PathBuf::from(String::from_utf8(bytes).map_err(|_| bad_metadata())?)
    } else {
        PathBuf::from(value)
    };
    if path.as_os_str().as_encoded_bytes().contains(&0) {
        return Err(bad_metadata());
    }
    Ok(path.is_absolute().then_some(path))
}

fn workspace_uris(value: Option<String>) -> Result<Option<PathBuf>> {
    let Some(value) = value.filter(|value| !value.trim().is_empty()) else {
        return Ok(None);
    };
    let paths: Vec<String> = serde_json::from_str(&value).map_err(|_| bad_metadata())?;
    for uri in paths {
        if let Some(path) = workspace_path(&uri)? {
            return Ok(Some(path));
        }
    }
    Ok(None)
}

fn modified(value: Option<String>) -> Result<Option<Timestamp>> {
    value
        .filter(|value| !value.is_empty())
        .map(|value| {
            value
                .parse::<jiff::Timestamp>()
                .or_else(|_| value.replacen(' ', "T", 1).parse::<jiff::Timestamp>())
                .map(jiff::Timestamp::as_millisecond)
                .map_err(|_| bad_metadata())
        })
        .transpose()
}

fn title(value: Option<String>) -> Option<String> {
    value.filter(|value| !value.trim().is_empty())
}

fn field<T: Default, E>(value: std::result::Result<T, E>, malformed: &mut bool) -> T {
    value.unwrap_or_else(|_| {
        *malformed = true;
        T::default()
    })
}

fn parent_id(parent: Option<String>, id: &str) -> Result<Option<String>> {
    let parent = parent.filter(|parent| !parent.is_empty());
    if parent
        .as_ref()
        .is_some_and(|parent| !valid_id(parent) || parent == id)
    {
        return Err(bad_metadata());
    }
    Ok(parent)
}

fn summary(row: &Row<'_>, id: &str) -> Summary {
    let mut malformed = false;
    Summary {
        title: title(field(row.get(1), &mut malformed)),
        count: field(row.get(2), &mut malformed),
        cwd: field(
            row.get(3).map_err(Error::from).and_then(workspace_uris),
            &mut malformed,
        ),
        parent: field(
            row.get(4)
                .map_err(Error::from)
                .and_then(|parent| parent_id(parent, id)),
            &mut malformed,
        ),
        modified: field(
            row.get(5).map_err(Error::from).and_then(modified),
            &mut malformed,
        ),
        archived: None,
        malformed,
    }
}

#[derive(Clone, Copy)]
struct Rows<'a> {
    hidden: &'a str,
    wanted: Option<&'a str>,
}

impl Rows<'_> {
    fn filter(self) -> String {
        let unlisted = sqlite::unlisted("conversation_id");
        if self.wanted.is_some() {
            format!("{unlisted} AND conversation_id=?2")
        } else {
            unlisted
        }
    }

    fn values(&self) -> impl rusqlite::Params {
        rusqlite::params_from_iter(std::iter::once(self.hidden).chain(self.wanted))
    }
}

fn summaries(
    connection: &Connection,
    selected: Rows<'_>,
    malformed: &mut bool,
) -> Result<BTreeMap<String, Summary>> {
    if !sqlite::table_exists(connection, "conversation_summaries")? {
        return Err(bad_metadata());
    }
    let columns = sqlite::columns(connection, "conversation_summaries")?;
    sqlite::require(
        &columns,
        &["conversation_id"],
        "Antigravity conversation summary",
    )?;
    let sql = format!(
        "SELECT conversation_id, {}, {}, {}, {}, {} FROM conversation_summaries WHERE {}",
        sqlite::optional(&columns, "title"),
        sqlite::optional(&columns, "step_count"),
        sqlite::optional(&columns, "workspace_uris"),
        sqlite::optional(&columns, "parent_conversation_id"),
        sqlite::optional(&columns, "last_modified_time"),
        selected.filter()
    );
    let mut statement = connection.prepare(&sql)?;
    let mut rows = statement.query(selected.values())?;
    let mut summaries = BTreeMap::new();
    while let Some(row) = rows.next()? {
        let id: String = field(row.get(0), malformed);
        if valid_id(&id) {
            let summary = summary(row, &id);
            summaries.insert(id, summary);
        } else {
            *malformed = true;
        }
    }
    Ok(summaries)
}

fn supplement(
    connection: &Connection,
    selected: Rows<'_>,
    summaries: &mut BTreeMap<String, Summary>,
    malformed: &mut bool,
) -> Result<()> {
    if sqlite::table_exists(connection, "conversation_parents")? {
        let mut statement = connection.prepare(&format!(
            "SELECT conversation_id,parent_id FROM conversation_parents WHERE {}",
            selected.filter()
        ))?;
        let mut rows = statement.query(selected.values())?;
        while let Some(row) = rows.next()? {
            let id: String = field(row.get(0), malformed);
            if let Some(info) = summaries.get_mut(&id) {
                let parent = field(
                    row.get(1)
                        .map_err(Error::from)
                        .and_then(|parent| parent_id(parent, &id)),
                    &mut info.malformed,
                );
                info.parent = info.parent.take().or(parent);
            }
        }
    }
    if sqlite::table_exists(connection, "conversations_fts")? {
        let columns = sqlite::columns(connection, "conversations_fts")?;
        if columns.contains("conversation_id") && columns.contains("chunk_index") {
            let sql = format!(
                "SELECT conversation_id, {}, {}, {} FROM conversations_fts WHERE chunk_index=-1 AND {} ORDER BY rowid DESC",
                sqlite::optional(&columns, "archived"),
                sqlite::optional(&columns, "title"),
                sqlite::optional(&columns, "workspace"),
                selected.filter()
            );
            let mut statement = connection.prepare(&sql)?;
            let mut rows = statement.query(selected.values())?;
            let mut seen = BTreeMap::new();
            while let Some(row) = rows.next()? {
                let id: String = field(row.get(0), malformed);
                if let Some(info) = summaries.get_mut(&id) {
                    let archived: Option<i64> = field(row.get(1), &mut info.malformed);
                    let name: Option<String> = field(row.get(2), &mut info.malformed);
                    let workspace: Option<String> = field(row.get(3), &mut info.malformed);
                    let values = (archived, name, workspace);
                    if let Some(previous) = seen.get(&id) {
                        info.malformed |= previous != &values;
                        continue;
                    }
                    seen.insert(id, values.clone());
                    let (archived, name, workspace) = values;
                    info.archived = archived.map(|value| value != 0);
                    info.title = info.title.take().or_else(|| title(name));
                    if info.cwd.is_none()
                        && let Some(workspace) = workspace
                    {
                        info.cwd = field(workspace_path(&workspace), &mut info.malformed);
                    }
                }
            }
        }
    }
    Ok(())
}

fn load_summaries(
    connection: &Connection,
    selected: Rows<'_>,
) -> Result<(BTreeMap<String, Summary>, bool, bool)> {
    let mut malformed = false;
    let mut supplemental = false;
    let mut rows = summaries(connection, selected, &mut malformed)?;
    if supplement(connection, selected, &mut rows, &mut supplemental).is_err() {
        supplemental = true;
    }
    if let Some(id) = selected.wanted {
        let mut parent = rows.get(id).and_then(|row| row.parent.clone());
        while let Some(id) = parent.filter(|id| !rows.contains_key(id)) {
            let ancestor = Rows {
                wanted: Some(&id),
                ..selected
            };
            let Ok(mut next) = summaries(connection, ancestor, &mut malformed) else {
                malformed = true;
                break;
            };
            if supplement(connection, ancestor, &mut next, &mut supplemental).is_err() {
                supplemental = true;
            }
            parent = next.get(&id).and_then(|row| row.parent.clone());
            rows.extend(next);
        }
    }
    Ok((rows, malformed, supplemental))
}

fn optional_file(path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() && metadata.len() <= MAX_METADATA_BYTES => {
            let mut bytes = Vec::new();
            fs::File::open(path)
                .and_then(|file| file.take(MAX_METADATA_BYTES + 1).read_to_end(&mut bytes))
                .map_err(|source| Error::Io {
                    path: path.into(),
                    source,
                })?;
            if bytes.len() as u64 > MAX_METADATA_BYTES {
                return Err(bad_metadata());
            }
            Ok(Some(bytes))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        _ => Err(bad_metadata()),
    }
}

fn add_workspace(
    map: &mut BTreeMap<String, BTreeSet<PathBuf>>,
    id: &str,
    workspace: &str,
) -> Result<()> {
    if valid_id(id)
        && let Some(path) = workspace_path(workspace)?
    {
        map.entry(id.into()).or_default().insert(path);
    }
    Ok(())
}

fn unique_workspace(map: &BTreeMap<String, BTreeSet<PathBuf>>, id: &str) -> Option<PathBuf> {
    let paths = map.get(id)?;
    (paths.len() == 1).then(|| paths.first().cloned()).flatten()
}

impl Catalog {
    pub(super) fn load(
        root: &Path,
        snapshot: Option<&PrivateSnapshot>,
        wanted: Option<&str>,
        guard: &Guard,
        now: Timestamp,
    ) -> Self {
        let mut catalog = Self::default();
        if let Some(snapshot) = snapshot {
            let hidden = guard.ids(Agent::Antigravity);
            let selected = Rows {
                hidden: &hidden,
                wanted,
            };
            let loaded = sqlite::open(snapshot).and_then(|connection| {
                let loaded = load_summaries(&connection, selected)?;
                let excluded = sqlite::lists_rows(
                    &connection,
                    "conversation_summaries",
                    "conversation_id",
                    guard,
                    Agent::Antigravity,
                )?;
                Ok((loaded, excluded))
            });
            if let Ok(((summaries, malformed, supplemental), excluded)) = loaded {
                catalog.excluded = excluded;
                catalog.summaries = summaries;
                if malformed {
                    catalog.summary_error(root);
                }
                if supplemental {
                    catalog.advisories.push(diagnostic(
                        Agent::Antigravity,
                        &root.join("conversation_summaries.db"),
                        "malformed_metadata",
                        "Antigravity supplemental summary metadata could not be fully decoded",
                    ));
                }
            } else {
                catalog.summary_error(root);
            }
        }
        if wanted.is_none_or(|id| {
            catalog
                .summaries
                .get(id)
                .is_none_or(|summary| summary.cwd.is_none())
        }) {
            catalog.read_history(root, guard, now);
            catalog.read_cache(root, guard);
        }
        catalog
    }

    fn summary_error(&mut self, root: &Path) {
        self.diagnostics.push(diagnostic(
            Agent::Antigravity,
            &root.join("conversation_summaries.db"),
            "malformed_metadata",
            "Antigravity conversation summaries could not be fully decoded",
        ));
    }

    fn read_history(&mut self, root: &Path, guard: &Guard, now: Timestamp) {
        let path = root.join("history.jsonl");
        if guard.hides(&path) {
            return;
        }
        if fs::symlink_metadata(&path)
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        {
            return;
        }
        if fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.len() > MAX_METADATA_BYTES) {
            self.advisories.push(diagnostic(
                Agent::Antigravity,
                &path,
                "metadata_unavailable",
                "Antigravity prompt history exceeds the metadata size limit",
            ));
            return;
        }
        let mut malformed = false;
        if let Ok(tally) = records(&path, now, &mut |_, record| {
            if let (Some(id), Some(workspace)) = (
                record["conversationId"].as_str(),
                record["workspace"].as_str(),
            ) && !guard.lists_id(Agent::Antigravity, id)
            {
                malformed |= add_workspace(&mut self.history, id, workspace).is_err();
            }
            Ok(true)
        }) {
            if tally.malformed > 0 || malformed {
                self.advisories.push(diagnostic(
                    Agent::Antigravity,
                    &path,
                    "malformed_metadata",
                    "Antigravity prompt history contains malformed records",
                ));
            }
        } else {
            self.advisories.push(diagnostic(
                Agent::Antigravity,
                &path,
                "metadata_unavailable",
                "Antigravity prompt history could not be read",
            ));
        }
    }

    fn read_cache(&mut self, root: &Path, guard: &Guard) {
        let directory = root.join("cache");
        let path = directory.join("last_conversations.json");
        if guard.hides(&path) {
            return;
        }
        let read = match fs::symlink_metadata(&directory) {
            Ok(metadata) if metadata.is_dir() => optional_file(&path),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            _ => Err(bad_metadata()),
        };
        match read.and_then(|data| {
            data.map(|data| {
                serde_json::from_slice::<BTreeMap<String, String>>(&data)
                    .map_err(|_| bad_metadata())
            })
            .transpose()
        }) {
            Ok(Some(entries)) => {
                let mut malformed = false;
                for (workspace, id) in entries
                    .into_iter()
                    .filter(|(_, id)| !guard.lists_id(Agent::Antigravity, id))
                {
                    malformed |= add_workspace(&mut self.cache, &id, &workspace).is_err();
                }
                if malformed {
                    self.advisories.push(diagnostic(
                        Agent::Antigravity,
                        &path,
                        "malformed_metadata",
                        "Antigravity workspace cache contains invalid workspace paths",
                    ));
                }
            }
            Ok(None) => {}
            Err(_) => {
                self.advisories.push(diagnostic(
                    Agent::Antigravity,
                    &path,
                    "metadata_unavailable",
                    "Antigravity workspace cache could not be read",
                ));
            }
        }
    }

    pub(super) fn ids(&self) -> impl Iterator<Item = &String> {
        self.summaries.keys()
    }

    fn cwd(&self, id: &str) -> (Option<PathBuf>, bool) {
        let mut current = Some(id);
        let mut seen = BTreeSet::new();
        let mut malformed = false;
        while let Some(id) = current {
            if !seen.insert(id) {
                return (None, true);
            }
            let summary = self.summaries.get(id);
            malformed |= summary.is_some_and(|summary| summary.malformed);
            let cwd = summary
                .and_then(|summary| summary.cwd.clone())
                .or_else(|| unique_workspace(&self.history, id))
                .or_else(|| unique_workspace(&self.cache, id));
            if cwd.is_some() {
                return (cwd, malformed);
            }
            current = summary.and_then(|summary| summary.parent.as_deref());
        }
        (None, malformed)
    }

    pub(super) fn header(&self, id: &str, annotation: Annotation) -> Header {
        let summary = self.summaries.get(id);
        let (cwd, malformed) = self.cwd(id);
        Header {
            title: title(
                annotation
                    .title
                    .or_else(|| summary.and_then(|info| info.title.clone())),
            ),
            cwd,
            parent: summary.and_then(|info| info.parent.clone()),
            count: summary.and_then(|info| info.count),
            modified: summary.and_then(|info| info.modified),
            archived: annotation
                .archived
                .or_else(|| summary.and_then(|info| info.archived))
                .unwrap_or_default(),
            status: if summary.is_none() {
                SummaryStatus::Missing
            } else if malformed {
                SummaryStatus::Malformed
            } else {
                SummaryStatus::Present
            },
            summary_cwd: summary.is_some_and(|summary| summary.cwd.is_some()),
        }
    }
}

#[derive(Default)]
pub(super) struct Annotation {
    title: Option<String>,
    archived: Option<bool>,
}

pub(super) fn annotation(path: &Path) -> Result<Annotation> {
    let Some(bytes) = optional_file(path)? else {
        return Ok(Annotation::default());
    };
    let text = std::str::from_utf8(&bytes).map_err(|_| bad_metadata())?;
    parse_annotation(text)
}

fn token(text: &str) -> Result<Option<(&str, &str)>> {
    let text = text.trim_start();
    let Some(first) = text.chars().next() else {
        return Ok(None);
    };
    if matches!(first, '"' | '\'') {
        let mut escape = false;
        for (index, ch) in text.char_indices().skip(1) {
            if escape {
                escape = false;
            } else if ch == '\\' {
                escape = true;
            } else if ch == first {
                return Ok(Some(text.split_at(index + ch.len_utf8())));
            }
        }
        return Err(bad_metadata());
    }
    if matches!(first, ':' | '{' | '}' | '<' | '>' | ',' | ';') {
        return Ok(Some(text.split_at(first.len_utf8())));
    }
    let end = text
        .find(|ch: char| {
            ch.is_whitespace() || matches!(ch, ':' | '{' | '}' | '<' | '>' | ',' | ';' | '"' | '\'')
        })
        .unwrap_or(text.len());
    Ok(Some(text.split_at(end)))
}

fn quoted(token: &str) -> Result<String> {
    if let Ok(value) = serde_json::from_str::<String>(token) {
        return Ok(value);
    }
    let bytes = token.as_bytes();
    if bytes.len() < 2 || !matches!(bytes[0], b'"' | b'\'') || bytes.first() != bytes.last() {
        return Err(bad_metadata());
    }
    let mut remaining = bytes[1..bytes.len() - 1].iter().copied().peekable();
    let mut decoded = Vec::new();
    while let Some(byte) = remaining.next() {
        if byte != b'\\' {
            decoded.push(byte);
            continue;
        }
        let escape = remaining.next().ok_or_else(bad_metadata)?;
        let value = match escape {
            b'a' => 7,
            b'b' => 8,
            b'f' => 12,
            b'n' => b'\n',
            b'r' => b'\r',
            b't' => b'\t',
            b'v' => 11,
            b'\\' | b'\'' | b'"' | b'?' => escape,
            b'x' => {
                let mut value = 0;
                let mut count = 0;
                while count < 2
                    && let Some(digit) = remaining
                        .peek()
                        .and_then(|byte| char::from(*byte).to_digit(16))
                {
                    value = value * 16 + digit;
                    remaining.next();
                    count += 1;
                }
                if count == 0 {
                    return Err(bad_metadata());
                }
                u8::try_from(value).map_err(|_| bad_metadata())?
            }
            b'0'..=b'7' => {
                let mut value = u16::from(escape - b'0');
                for _ in 0..2 {
                    let Some(digit @ b'0'..=b'7') = remaining.peek().copied() else {
                        break;
                    };
                    remaining.next();
                    value = value * 8 + u16::from(digit - b'0');
                }
                u8::try_from(value).map_err(|_| bad_metadata())?
            }
            _ => return Err(bad_metadata()),
        };
        decoded.push(value);
    }
    String::from_utf8(decoded).map_err(|_| bad_metadata())
}

fn parse_annotation(mut text: &str) -> Result<Annotation> {
    let mut annotation = Annotation::default();
    let mut depth = 0u32;
    while let Some((word, rest)) = token(text)? {
        text = rest;
        match word {
            "{" | "<" => depth = depth.checked_add(1).ok_or_else(bad_metadata)?,
            "}" | ">" => depth = depth.checked_sub(1).ok_or_else(bad_metadata)?,
            "title" | "archived" if depth == 0 => {
                let Some((":", rest)) = token(text)? else {
                    return Err(bad_metadata());
                };
                let Some((value, rest)) = token(rest)? else {
                    return Err(bad_metadata());
                };
                text = rest;
                if word == "title" {
                    annotation.title = Some(quoted(value)?);
                } else {
                    annotation.archived = Some(match value {
                        "true" | "1" => true,
                        "false" | "0" => false,
                        _ => return Err(bad_metadata()),
                    });
                }
            }
            _ => {}
        }
    }
    if depth != 0 {
        return Err(bad_metadata());
    }
    Ok(annotation)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Exclusions, testing::context};
    use serde_json::json;

    #[test]
    fn the_summary_row_of_a_listed_conversation_is_not_read() {
        let dir = tempfile::tempdir().unwrap();
        let database = dir.path().join("conversation_summaries.db");
        Connection::open(&database)
            .unwrap()
            .execute_batch(
                r#"CREATE TABLE conversation_summaries(conversation_id TEXT, workspace_uris TEXT, parent_conversation_id TEXT);
                INSERT INTO conversation_summaries VALUES('held','["file:///fixture/project"]',NULL),('open',NULL,'held');"#,
            )
            .unwrap();
        let (snapshot, _) = sqlite::snapshot(&database).unwrap();
        let ctx = context(dir.path());
        let list = br#"{"version": 1, "sessions": ["antigravity:held"], "paths": []}"#;
        let guard = Guard::new(&Exclusions::parse(list).unwrap(), &ctx.roots, &ctx.cwd);
        let catalog = Catalog::load(dir.path(), Some(&snapshot), None, &guard, 0);
        assert_eq!(catalog.ids().collect::<Vec<_>>(), ["open"]);
        assert!(catalog.excluded);
    }

    #[test]
    fn history_and_cache_lines_of_a_listed_conversation_are_discarded() {
        let dir = tempfile::tempdir().unwrap();
        let history = ["held", "open"].map(|id| {
            json!({"conversationId": id, "workspace": "/fixture/project"}).to_string() + "\n"
        });
        fs::write(dir.path().join("history.jsonl"), history.concat()).unwrap();
        fs::create_dir(dir.path().join("cache")).unwrap();
        let cache = json!({"/fixture/held": "held", "/fixture/open": "open"});
        let path = dir.path().join("cache/last_conversations.json");
        fs::write(path, cache.to_string()).unwrap();
        let ctx = context(dir.path());
        let list = br#"{"version": 1, "sessions": ["antigravity:held"], "paths": []}"#;
        let guard = Guard::new(&Exclusions::parse(list).unwrap(), &ctx.roots, &ctx.cwd);
        let catalog = Catalog::load(dir.path(), None, None, &guard, 0);
        assert_eq!(catalog.history.keys().collect::<Vec<_>>(), ["open"]);
        assert_eq!(catalog.cache.keys().collect::<Vec<_>>(), ["open"]);
    }
}
