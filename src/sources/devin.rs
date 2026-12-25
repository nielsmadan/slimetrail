use super::{
    Source, sqlite,
    value::{diagnostic, flatten, string},
};
use crate::{
    Agent, Context, Discovery, DiscoveryCache, Entry, Kind, ParsedSession, RawSession, Result,
    Searchable, Session, SessionKey, SourceState, Timestamp, TitleOrigin, exclude::Guard, hex::hex,
};
use rusqlite::{Connection, Row};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::Arc,
};

pub struct Devin {
    staging: Option<PathBuf>,
    guard: Guard,
}

impl Devin {
    fn snapshot_for(&self, raw: &RawSession) -> Result<Arc<crate::PrivateSnapshot>> {
        sqlite::snapshot_for(raw, self.staging.as_deref(), "Devin")
    }

    pub fn new(ctx: &Context) -> Self {
        Self {
            staging: None,
            guard: Guard::of(ctx),
        }
    }

    pub(crate) fn with_staging(ctx: &Context, staging: &Path) -> Self {
        Self {
            staging: Some(staging.into()),
            ..Self::new(ctx)
        }
    }
}

struct Node {
    parent: Option<i64>,
    message: Option<Value>,
    metadata: Value,
    created_at: Option<i64>,
}

struct Header {
    title: Option<String>,
    cwd: Option<PathBuf>,
    created_at: Option<i64>,
    last_activity_at: Option<i64>,
    main_chain_id: Option<i64>,
}

fn session_query(connection: &Connection) -> Result<String> {
    let session = sqlite::columns(connection, "sessions")?;
    sqlite::require(
        &session,
        &["id", "main_chain_id"],
        "Devin sessions database",
    )?;
    sqlite::require(
        &sqlite::columns(connection, "message_nodes")?,
        &["session_id", "node_id", "parent_node_id", "chat_message"],
        "Devin sessions database",
    )?;
    Ok(format!(
        "SELECT id, {}, {}, {}, {}, main_chain_id FROM sessions",
        sqlite::optional(&session, "title"),
        sqlite::optional(&session, "working_directory"),
        sqlite::optional(&session, "created_at"),
        sqlite::optional(&session, "last_activity_at"),
    ))
}

struct Queries {
    sessions: String,
    heads: BTreeSet<String>,
    nodes: String,
}

impl Queries {
    fn new(connection: &Connection) -> Result<Self> {
        Ok(Self {
            sessions: session_query(connection)?,
            heads: sqlite::columns(connection, "subagent_heads")?,
            nodes: node_select(connection)?,
        })
    }

    fn header(&self) -> String {
        format!("{} WHERE id=?", self.sessions)
    }

    fn head(&self) -> String {
        format!(
            "SELECT chain_node_id, {} FROM subagent_heads WHERE session_id=? AND agent_id=?",
            sqlite::optional(&self.heads, "updated_at"),
        )
    }

    fn nodes_of(&self) -> String {
        format!(
            "{} WHERE session_id=?1 AND (?2 IS NULL OR node_id IN (SELECT value FROM json_each(?2))) ORDER BY node_id",
            self.nodes
        )
    }
}

/// A subagent's messages sit among its parent's rows, so a listed one is told apart by its chain.
fn visible_nodes(
    connection: &Connection,
    queries: &Queries,
    guard: &Guard,
    session: &str,
) -> Result<Option<BTreeSet<i64>>> {
    if !guard.lists_subagent_of(session) {
        return Ok(None);
    }
    let children = subagent_heads(connection, queries, Some(session))?
        .into_iter()
        .map(|(parent, agent, head)| (key(&format!("{parent}/{agent}")), head[0].as_i64()))
        .collect::<Vec<_>>();
    if !children.iter().any(|(key, _)| guard.lists(key)) {
        return Ok(None);
    }
    let parents: BTreeMap<i64, Option<i64>> = connection
        .prepare("SELECT node_id, parent_node_id FROM message_nodes WHERE session_id=?")?
        .query_map([session], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<std::result::Result<_, _>>()?;
    let main: Option<i64> = connection.query_row(
        "SELECT main_chain_id FROM sessions WHERE id=?",
        [session],
        |row| row.get(0),
    )?;
    let mut metadata = connection.prepare(&format!(
        "SELECT {} FROM message_nodes WHERE session_id=? AND node_id IN (SELECT value FROM json_each(?))",
        sqlite::optional(&sqlite::columns(connection, "message_nodes")?, "metadata")
    ))?;
    let mut heads: Vec<i64> = children
        .into_iter()
        .filter(|(key, _)| !guard.lists(key))
        .filter_map(|(_, head)| head)
        .chain(main)
        .collect();
    let mut visible = BTreeSet::new();
    while !heads.is_empty() {
        let mut reached = Vec::new();
        while let Some(id) = heads.pop() {
            if let Some(parent) = parents.get(&id).filter(|_| visible.insert(id)) {
                reached.push(id);
                heads.extend(parent);
            }
        }
        let mut rows = metadata.query((session, serde_json::to_string(&reached)?))?;
        while let Some(row) = rows.next()? {
            let text: Option<String> = row.get(0)?;
            heads.extend(
                text.and_then(|text| serde_json::from_str::<Value>(&text).ok())
                    .and_then(|metadata| summarized_from(&metadata)),
            );
        }
    }
    Ok(Some(visible))
}

fn key(id: &str) -> SessionKey {
    SessionKey {
        agent: Agent::Devin,
        id: id.into(),
    }
}

fn subagent_heads(
    connection: &Connection,
    queries: &Queries,
    session: Option<&str>,
) -> Result<Vec<(String, String, Value)>> {
    let heads = &queries.heads;
    if !["session_id", "agent_id", "chain_node_id"]
        .iter()
        .all(|name| heads.contains(*name))
    {
        return Ok(Vec::new());
    }
    Ok(connection
        .prepare(&format!(
            "SELECT session_id, agent_id, chain_node_id, {} FROM subagent_heads WHERE ?1 IS NULL OR session_id=?1 ORDER BY session_id, agent_id",
            sqlite::optional(heads, "updated_at"),
        ))?
        .query_map([session], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                json!([sqlite::key_value(row.get_ref(2)?), sqlite::key_value(row.get_ref(3)?)]),
            ))
        })?
        .collect::<std::result::Result<_, _>>()?)
}

#[derive(Default)]
struct Content {
    front: Sha256,
    nodes: Sha256,
}

fn hash_node(hasher: &mut Sha256, row: &Row<'_>) -> Result<()> {
    sqlite::hash_row(hasher, b'n', row, row.as_ref().column_count() - 1)
}

impl Content {
    fn row(&mut self, tag: u8, row: &Row<'_>) -> Result<()> {
        sqlite::hash_full_row(&mut self.front, tag, row)
    }

    fn finish(self) -> SourceState {
        let nodes = self.nodes.clone().finalize().to_vec();
        self.finish_with(&nodes)
    }

    fn finish_with(mut self, nodes: &[u8]) -> SourceState {
        self.front.update(nodes);
        SourceState::Content {
            sha256: hex(Sha256::digest(self.front.finalize())),
        }
    }
}

fn split(id: &str) -> (&str, Option<&str>) {
    id.split_once('/')
        .map_or((id, None), |(parent, agent)| (parent, Some(agent)))
}

fn node_select(connection: &Connection) -> Result<String> {
    let node_columns = sqlite::columns(connection, "message_nodes")?;
    Ok(format!(
        "SELECT node_id, parent_node_id, chat_message, {}, {}, session_id FROM message_nodes",
        sqlite::optional(&node_columns, "metadata"),
        sqlite::optional(&node_columns, "created_at"),
    ))
}

fn node_digests(
    connection: &Connection,
    queries: &Queries,
    guard: &Guard,
    needed: &BTreeSet<&str>,
) -> Result<BTreeMap<String, Vec<u8>>> {
    if needed.is_empty() {
        return Ok(BTreeMap::new());
    }
    let mut whole = BTreeSet::new();
    let mut digests = BTreeMap::new();
    for &session in needed {
        if let Some(visible) = visible_nodes(connection, queries, guard, session)? {
            let mut content = Content::default();
            node_rows(
                connection,
                queries,
                session,
                Some(&visible),
                &mut content,
                |_| Ok(()),
            )?;
            digests.insert(session.to_owned(), content.nodes.finalize().to_vec());
        } else {
            whole.insert(session);
        }
    }
    let query = format!(
        "{} WHERE session_id IN (SELECT value FROM json_each(?)) ORDER BY session_id, node_id",
        queries.nodes
    );
    let mut statement = connection.prepare(&query)?;
    let mut rows = statement.query([serde_json::to_string(&whole)?])?;
    let mut current: Option<(String, Sha256)> = None;
    while let Some(row) = rows.next()? {
        let session: String = row.get(5)?;
        if current.as_ref().is_none_or(|(id, _)| *id != session) {
            if let Some((id, hasher)) = current.take() {
                digests.insert(id, hasher.finalize().to_vec());
            }
            current = Some((session, Sha256::default()));
        }
        if let Some((_, hasher)) = current.as_mut() {
            hash_node(hasher, row)?;
        }
    }
    if let Some((id, hasher)) = current {
        digests.insert(id, hasher.finalize().to_vec());
    }
    Ok(digests)
}

fn content(
    connection: &Connection,
    queries: &Queries,
    id: &str,
    digests: &BTreeMap<String, Vec<u8>>,
) -> Result<SourceState> {
    let (parent, agent) = split(id);
    let mut content = Content::default();
    let header = load_header(connection, queries, parent, &mut content)?;
    chain_head(connection, queries, parent, agent, &header, &mut content)?;
    let nodes = digests
        .get(parent)
        .cloned()
        .unwrap_or_else(|| Sha256::default().finalize().to_vec());
    Ok(content.finish_with(&nodes))
}

fn discovery(
    ctx: &Context,
    previous: &DiscoveryCache,
    staging: Option<&Path>,
    guard: &Guard,
) -> Result<Discovery> {
    let path = &ctx.roots.devin_sessions_db;
    let dependencies = sqlite::dependencies(path);
    let complete_agents = BTreeSet::from([Agent::Devin]);
    if guard.hides_any(&dependencies) {
        return Ok(Discovery::left_out(Agent::Devin, guard));
    }
    let (snapshot, _) = sqlite::snapshot_at(path, staging)?;
    let connection = sqlite::open(&snapshot)?;
    let transaction = connection.unchecked_transaction()?;
    let queries = Queries::new(&transaction)?;
    let hidden = guard.ids(Agent::Devin);
    let rows = session_rows(&transaction, &queries, &hidden)?;
    let mut by_id = BTreeMap::new();
    for (id, row) in &rows {
        by_id.entry(id.as_str()).or_insert(row);
    }
    let nodes = node_totals(&transaction, &hidden)?;
    let aggregate = |id: &str| nodes.get(id).cloned().unwrap_or(Value::Null);
    let parents = rows
        .iter()
        .map(|(id, row)| (id.clone(), json!(["session", row, aggregate(id)])));
    let (left_out, children): (Vec<_>, Vec<_>) = subagent_heads(&transaction, &queries, None)?
        .into_iter()
        .partition(|(session, agent, _)| guard.lists(&key(&format!("{session}/{agent}"))));
    let excluded = sqlite::lists_rows(&transaction, "sessions", "id", guard, Agent::Devin)?
        || !left_out.is_empty();
    let children = children
        .into_iter()
        .filter_map(|(session, agent, head)| {
            let row = by_id.get(session.as_str())?;
            Some((
                format!("{session}/{agent}"),
                json!(["subagent", row, aggregate(&session), head]),
            ))
        })
        .collect::<Vec<_>>();
    let found = parents
        .chain(children)
        .map(|(id, key)| {
            if id.is_empty() {
                return Err(crate::Error::InvalidArgument(
                    "Devin session has no identity".into(),
                ));
            }
            let fingerprint = sqlite::change_fingerprint(&key)?;
            Ok((id, fingerprint))
        })
        .collect::<Result<Vec<_>>>()?;
    let needed: BTreeSet<&str> = found
        .iter()
        .filter(|(id, fingerprint)| {
            previous.verify
                && sqlite::cached_source(
                    previous,
                    path,
                    Agent::Devin,
                    id,
                    &dependencies,
                    fingerprint,
                )
                .is_some()
        })
        .map(|(id, _)| split(id).0)
        .collect();
    let digests = node_digests(&transaction, &queries, guard, &needed)?;
    let sessions = sqlite::raw_sessions(
        &found,
        previous,
        Agent::Devin,
        path,
        &dependencies,
        &snapshot,
        |id| content(&transaction, &queries, id, &digests),
    );
    Ok(Discovery {
        sessions,
        complete_agents,
        excluded,
        matches: guard.met(),
        ..Discovery::default()
    })
}

fn session_rows(
    connection: &Connection,
    queries: &Queries,
    hidden: &str,
) -> Result<Vec<(String, Vec<Value>)>> {
    Ok(connection
        .prepare(&format!(
            "{} WHERE {}",
            queries.sessions,
            sqlite::unlisted("id")
        ))?
        .query_map([hidden], |row| {
            Ok((row.get::<_, String>(0)?, sqlite::row_values(row)?))
        })?
        .collect::<std::result::Result<_, _>>()?)
}

fn node_totals(connection: &Connection, hidden: &str) -> Result<BTreeMap<String, Value>> {
    sqlite::aggregates(
        connection,
        &format!(
            "SELECT session_id, count(*), max(node_id), max(rowid) FROM message_nodes WHERE {} GROUP BY session_id",
            sqlite::unlisted("session_id")
        ),
        hidden,
    )
}

fn seconds(value: Option<i64>) -> Option<Timestamp> {
    value.filter(|s| *s > 0).map(|s| s.saturating_mul(1000))
}

fn node_rows(
    connection: &Connection,
    queries: &Queries,
    session: &str,
    visible: Option<&BTreeSet<i64>>,
    content: &mut Content,
    mut visit: impl FnMut(&Row<'_>) -> Result<()>,
) -> Result<()> {
    let visible = visible.map(serde_json::to_string).transpose()?;
    let mut statement = connection.prepare_cached(&queries.nodes_of())?;
    let mut rows = statement.query((session, visible))?;
    while let Some(row) = rows.next()? {
        hash_node(&mut content.nodes, row)?;
        visit(row)?;
    }
    Ok(())
}

fn load_nodes(
    connection: &Connection,
    queries: &Queries,
    guard: &Guard,
    session: &str,
    content: &mut Content,
) -> Result<(BTreeMap<i64, Node>, u64)> {
    let visible = visible_nodes(connection, queries, guard, session)?;
    let mut nodes = BTreeMap::new();
    let mut malformed = 0;
    node_rows(
        connection,
        queries,
        session,
        visible.as_ref(),
        content,
        |row| {
            let message = row
                .get::<_, Option<String>>(2)?
                .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                .filter(Value::is_object);
            if message.is_none() {
                malformed += 1;
            }
            let metadata = row
                .get::<_, Option<String>>(3)?
                .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                .unwrap_or(Value::Null);
            nodes.insert(
                row.get(0)?,
                Node {
                    parent: row.get(1)?,
                    message,
                    metadata,
                    created_at: row.get(4)?,
                },
            );
            Ok(())
        },
    )?;
    Ok((nodes, malformed))
}

fn chain(nodes: &BTreeMap<i64, Node>, head: i64) -> (Vec<i64>, bool) {
    let mut ids = Vec::new();
    let mut seen = BTreeSet::new();
    let mut current = Some(head);
    while let Some(id) = current {
        if !seen.insert(id) {
            return (ids.into_iter().rev().collect(), false);
        }
        let Some(node) = nodes.get(&id) else {
            return (ids.into_iter().rev().collect(), false);
        };
        ids.push(id);
        current = node.parent;
    }
    (ids.into_iter().rev().collect(), true)
}

fn telemetry_source(message: &Value) -> &str {
    message["metadata"]["telemetry"]["source"]
        .as_str()
        .unwrap_or("")
}

// Compaction moves earlier turns off the live chain; this points at their head.
fn summarized_from(metadata: &Value) -> Option<i64> {
    metadata["summarized_from"].as_i64()
}

fn prior_ids(node: &Node) -> Vec<i64> {
    node.metadata["extensions"]["compact/prior_node_ids"]
        .as_array()
        .map(|ids| ids.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default()
}

fn expand(
    nodes: &BTreeMap<i64, Node>,
    head: i64,
    expanded: &mut BTreeSet<i64>,
    order: &mut Vec<i64>,
) -> bool {
    let (ids, intact) = chain(nodes, head);
    let mut complete = intact;
    for id in ids {
        if let Some(previous) =
            summarized_from(&nodes[&id].metadata).filter(|_| expanded.insert(id))
        {
            complete &= expand(nodes, previous, expanded, order);
        }
        order.push(id);
    }
    complete
}

fn timestamp(message: &Value, node: &Node) -> (Option<Timestamp>, Option<String>) {
    let raw = string(&message["metadata"], "created_at");
    let parsed = raw
        .as_deref()
        .and_then(|text| text.parse::<jiff::Timestamp>().ok())
        .map(jiff::Timestamp::as_millisecond);
    (parsed.or_else(|| seconds(node.created_at)), raw)
}

struct Item {
    role: &'static str,
    kind: Kind,
    subtype: Option<&'static str>,
    tool_name: Option<String>,
    automated: bool,
    searchable: Searchable,
    text: String,
}

const fn item(role: &'static str, kind: Kind, subtype: Option<&'static str>, text: String) -> Item {
    Item {
        role,
        kind,
        subtype,
        tool_name: None,
        automated: false,
        searchable: Searchable::Text,
        text,
    }
}

fn items(message: &Value) -> Vec<Item> {
    let content = flatten(&message["content"]);
    match message["role"].as_str().unwrap_or("") {
        "system" => match telemetry_source(message) {
            "compaction" => vec![Item {
                automated: true,
                ..item("meta", Kind::Meta, Some("compaction"), content)
            }],
            "response_interrupted" => vec![Item {
                automated: true,
                ..item("meta", Kind::Meta, Some("interrupted"), content)
            }],
            _ => Vec::new(),
        },
        "user" => vec![Item {
            automated: !(telemetry_source(message) == "user"
                && message["metadata"]["is_user_input"].as_bool() == Some(true)),
            ..item("user", Kind::Message, None, content)
        }],
        "assistant" => {
            let reasoning = flatten(&message["thinking"]["thinking"]);
            let calls = message["tool_calls"]
                .as_array()
                .map_or(&[][..], Vec::as_slice);
            [
                item("assistant", Kind::Meta, Some("reasoning"), reasoning),
                item("assistant", Kind::Message, None, content),
            ]
            .into_iter()
            .chain(calls.iter().map(|call| Item {
                tool_name: string(call, "name"),
                ..item(
                    "assistant",
                    Kind::Tool,
                    Some("tool_call"),
                    flatten(&serde_json::json!({
                        "name": call["name"],
                        "arguments": call["arguments"],
                    })),
                )
            }))
            .collect()
        }
        "tool" => vec![Item {
            searchable: Searchable::ToolResult,
            ..item("tool", Kind::Tool, Some("tool_result"), content)
        }],
        _ => Vec::new(),
    }
}

fn load_header(
    connection: &Connection,
    queries: &Queries,
    id: &str,
    content: &mut Content,
) -> Result<Header> {
    let mut statement = connection.prepare_cached(&queries.header())?;
    let mut rows = statement.query([id])?;
    let row = rows.next()?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
    content.row(b'h', row)?;
    Ok(Header {
        title: row
            .get::<_, Option<String>>(1)?
            .filter(|s| !s.trim().is_empty()),
        cwd: row
            .get::<_, Option<String>>(2)?
            .filter(|s| !s.is_empty())
            .map(PathBuf::from),
        created_at: row.get(3)?,
        last_activity_at: row.get(4)?,
        main_chain_id: row.get(5)?,
    })
}

fn chain_head(
    connection: &Connection,
    queries: &Queries,
    session: &str,
    agent: Option<&str>,
    header: &Header,
    content: &mut Content,
) -> Result<(Option<i64>, Option<Timestamp>)> {
    let Some(agent) = agent else {
        return Ok((header.main_chain_id, seconds(header.last_activity_at)));
    };
    let mut statement = connection.prepare_cached(&queries.head())?;
    let mut rows = statement.query([session, agent])?;
    let row = rows
        .next()?
        .ok_or_else(|| crate::Error::InvalidArgument("Devin subagent head is missing".into()))?;
    content.row(b's', row)?;
    let (head, updated): (i64, Option<i64>) = (row.get(0)?, row.get(1)?);
    Ok((
        Some(head),
        seconds(updated).or_else(|| seconds(header.last_activity_at)),
    ))
}

impl Source for Devin {
    fn agent(&self) -> Agent {
        Agent::Devin
    }

    fn discover(&self, ctx: &Context, previous: &DiscoveryCache) -> Result<Discovery> {
        Ok(
            discovery(ctx, previous, self.staging.as_deref(), &self.guard).unwrap_or_else(|_| {
                Discovery {
                    diagnostics: vec![diagnostic(
                        Agent::Devin,
                        &ctx.roots.devin_sessions_db,
                        "source_unavailable",
                        "Devin sessions database could not be read consistently or has an unsupported schema",
                    )],
                    ..Discovery::default()
                }
            }),
        )
    }

    fn parse(
        &self,
        raw: &RawSession,
        emit: &mut dyn FnMut(Entry) -> Result<()>,
    ) -> Result<ParsedSession> {
        let snapshot = self.snapshot_for(raw)?;
        let connection = sqlite::open(&snapshot)?;
        let transaction = connection.unchecked_transaction()?;
        let queries = Queries::new(&transaction)?;
        let (parent_id, agent_id) = split(&raw.key.id);
        let mut content = Content::default();
        let header = load_header(&transaction, &queries, parent_id, &mut content)?;
        let (head, freshness) = chain_head(
            &transaction,
            &queries,
            parent_id,
            agent_id,
            &header,
            &mut content,
        )?;
        let (nodes, mut malformed) =
            load_nodes(&transaction, &queries, &self.guard, parent_id, &mut content)?;
        let mut order = Vec::new();
        let complete_chain =
            head.is_none_or(|head| expand(&nodes, head, &mut BTreeSet::new(), &mut order));
        let mut session = Session {
            key: raw.key.clone(),
            title_origin: header
                .title
                .as_ref()
                .filter(|_| agent_id.is_none())
                .map(|_| TitleOrigin::Native),
            title: header.title.filter(|_| agent_id.is_none()),
            cwd: header.cwd,
            branch: None,
            started_at: seconds(header.created_at),
            updated_at: freshness,
            source_updated_at: freshness,
            parent: agent_id.map(|_| SessionKey {
                agent: Agent::Devin,
                id: parent_id.into(),
            }),
            archived: false,
            source: raw.source.clone(),
        };
        let mut emitted = BTreeSet::new();
        let mut index = 0;
        let mut first = None;
        for id in order {
            let node = &nodes[&id];
            if prior_ids(node).iter().any(|prior| emitted.contains(prior)) || !emitted.insert(id) {
                continue;
            }
            let Some(message) = &node.message else {
                continue;
            };
            let (timestamp, timestamp_raw) = timestamp(message, node);
            for (ordinal, item) in items(message).into_iter().enumerate() {
                if item.text.trim().is_empty() {
                    continue;
                }
                super::derive_title(&mut session, item.role, item.kind, &item.text);
                first = first.or(timestamp);
                emit(Entry {
                    session: session.key.clone(),
                    index,
                    source_id: format!("node:{id}:{ordinal}"),
                    timestamp,
                    timestamp_raw: timestamp_raw.clone(),
                    role: item.role.into(),
                    kind: item.kind,
                    subtype: item.subtype.map(Into::into),
                    tool_name: item.tool_name,
                    automated: item.automated || session.parent.is_some(),
                    searchable: item.searchable,
                    text: item.text,
                })?;
                index += 1;
            }
        }
        if session.parent.is_some() {
            session.started_at = first.or(session.started_at);
        }
        if !complete_chain {
            malformed += 1;
        }
        let diagnostics = if malformed == 0 {
            Vec::new()
        } else {
            vec![diagnostic(
                Agent::Devin,
                Path::new(&raw.source),
                "malformed_records",
                "Devin session contains malformed or unlinked message nodes",
            )]
        };
        Ok(ParsedSession {
            session,
            complete: diagnostics.is_empty(),
            diagnostics,
            state: Some(content.finish()),
            recheck: false,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_rows_and_totals_leave_out_listed_sessions() {
        let store = Connection::open_in_memory().unwrap();
        store
            .execute_batch(include_str!("../../tests/fixtures/devin-schema.sql"))
            .unwrap();
        for id in ["held", "open"] {
            store
                .execute("INSERT INTO sessions(id) VALUES(?)", [id])
                .unwrap();
            store
                .execute("INSERT INTO message_nodes(session_id,node_id,chat_message,created_at) VALUES(?,1,'{}',1)", [id])
                .unwrap();
        }
        let queries = Queries::new(&store).unwrap();
        let rows = session_rows(&store, &queries, r#"["held"]"#).unwrap();
        assert_eq!(rows.iter().map(|(id, _)| id).collect::<Vec<_>>(), ["open"]);
        let totals = node_totals(&store, r#"["held"]"#).unwrap();
        assert_eq!(totals.keys().collect::<Vec<_>>(), ["open"]);
    }
}
