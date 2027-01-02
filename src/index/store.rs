use super::{
    IndexSession,
    cache::Lookup,
    coverage::{parse_searchable, searchable_name, searchable_start, stored_split},
    lineage::{Hidden, Lineages},
    links, lock, schema,
};
use crate::{
    Agent, CachedSource, Coverage, Diagnostic, DiscoveryCache, Entry, EntryFilter, Error, Kind,
    RawSession, Result, Searchable, Session, SessionKey, SourceState, TitleOrigin,
    exclude::{MultiMatcher, StoreResolver},
    sources::ConversationLinks,
};
use rusqlite::{Connection, OptionalExtension, Row, params, types::ValueRef};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    ops::{ControlFlow, RangeInclusive},
    path::{Path, PathBuf},
    sync::LazyLock,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SourceStatus {
    Pending,
    Fresh,
    Partial,
    Recheck,
    Failed,
}

impl SourceStatus {
    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Fresh => "fresh",
            Self::Partial | Self::Recheck => "partial",
            Self::Failed => "failed",
        }
    }

    const fn recheck(self) -> bool {
        matches!(self, Self::Recheck)
    }
}

const STATE_VERSION: u32 = 2;

/// Raise it when a Slugline update can read more of the Antigravity sessions stored as partial.
const ANTIGRAVITY_READER_VERSION: u32 = 1;

/// Marks an Antigravity session that stays partial, so that only a newer reader reads it again. Older
/// builds replace the mark whenever they write the row.
pub(super) fn partial_state(agent: Agent, status: SourceStatus) -> Option<SourceState> {
    (agent == Agent::Antigravity && status == SourceStatus::Partial).then_some(
        SourceState::PartialAntigravity {
            reader: ANTIGRAVITY_READER_VERSION,
        },
    )
}

/// The counterpart of `partial_state`: whether a newer reader could read more of a stored session.
fn read_by_older_reader(row: &CachedSource, partial: bool) -> bool {
    row.key.agent == Agent::Antigravity
        && partial
        && !matches!(
            row.state,
            Some(SourceState::PartialAntigravity { reader }) if reader >= ANTIGRAVITY_READER_VERSION
        )
}

#[derive(Serialize, Deserialize)]
struct StoredState<T> {
    version: u32,
    state: T,
}

fn encode_state(state: &SourceState) -> Result<String> {
    encode(&StoredState {
        version: STATE_VERSION,
        state,
    })
}

fn decode_state(stored: &str) -> Option<SourceState> {
    serde_json::from_str::<StoredState<SourceState>>(stored)
        .ok()
        .filter(|stored| stored.version == STATE_VERSION)
        .map(|stored| stored.state)
}

pub struct Document {
    pub session: SessionKey,
    pub role: Option<String>,
    pub entry_index: Option<u64>,
    pub kind: String,
    pub text: String,
    pub timestamp: Option<i64>,
}

pub(crate) struct Event {
    pub timestamp: Option<i64>,
    pub human_prompt: bool,
}

impl From<Entry> for Event {
    fn from(entry: Entry) -> Self {
        Self {
            timestamp: entry.timestamp,
            human_prompt: entry.role == "user" && entry.kind == Kind::Message && !entry.automated,
        }
    }
}

const SESSION_JOIN: &str = "JOIN sessions t ON t.namespace=x.namespace AND t.agent=x.agent AND t.id=x.id AND t.source=x.source";
const ENTRY_JOIN: &str = "LEFT JOIN entries e ON e.namespace=x.namespace AND e.agent=x.agent AND e.id=x.id AND e.source=x.source AND e.entry_index=x.entry_index";
const VISIBLE: &str = "JOIN sources s ON s.namespace=x.namespace AND s.agent=x.agent AND s.source=x.source JOIN refresh_runs r ON r.namespace=s.namespace AND r.agent=s.agent WHERE x.namespace=?1 AND s.status IN ('fresh','partial') AND s.generation>=COALESCE(r.published,0)";

fn kind_filter(parameter: u8) -> String {
    format!(
        "(x.kind='title' OR ?{parameter}='[]' OR x.kind IN (SELECT value FROM json_each(?{parameter})))"
    )
}

fn candidate_filter() -> String {
    format!(
        "x.namespace=?1 AND (x.agent,x.id) IN (SELECT json_extract(value,'$.agent'),json_extract(value,'$.id') FROM json_each(?2)) AND {}",
        kind_filter(3)
    )
}

fn fts_candidate_sql(join: &str) -> String {
    format!(
        "SELECT x.agent,x.id,x.document_id FROM search_fts {join} search_documents x ON x.document_id=search_fts.rowid AND x.has_nul=0 AND {} WHERE search_fts MATCH ?4",
        candidate_filter()
    )
}

fn multi_candidate_filter() -> String {
    format!(
        "(x.agent,x.namespace) IN (SELECT key,value FROM json_each(?1)) AND (x.agent,x.id) IN (SELECT json_extract(value,'$.agent'),json_extract(value,'$.id') FROM json_each(?2)) AND {}",
        kind_filter(3)
    )
}

fn multi_fts_candidate_sql(join: &str) -> String {
    format!(
        "SELECT x.agent,x.id,x.document_id FROM search_fts {join} search_documents x ON x.document_id=search_fts.rowid AND x.has_nul=0 AND {} WHERE search_fts MATCH ?4",
        multi_candidate_filter()
    )
}

static FTS_CANDIDATE_SQL: LazyLock<String> = LazyLock::new(|| fts_candidate_sql("CROSS JOIN"));
// Count all FTS matches when deciding whether to scan recent sessions directly.
static RECENT_FTS_CANDIDATE_SQL: LazyLock<String> =
    LazyLock::new(|| fts_candidate_sql("LEFT JOIN"));
static MULTI_FTS_CANDIDATE_SQL: LazyLock<String> =
    LazyLock::new(|| multi_fts_candidate_sql("CROSS JOIN"));
static MULTI_RECENT_FTS_CANDIDATE_SQL: LazyLock<String> =
    LazyLock::new(|| multi_fts_candidate_sql("LEFT JOIN"));
static NUL_CANDIDATE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT x.agent,x.id,x.document_id FROM search_documents x INDEXED BY documents_nul WHERE x.has_nul=1 AND {}",
        candidate_filter()
    )
});
static MULTI_NUL_CANDIDATE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT x.agent,x.id,x.document_id FROM search_documents x INDEXED BY documents_nul WHERE x.has_nul=1 AND {}",
        multi_candidate_filter()
    )
});

const COMMON_FTS_MATCHES: usize = 8192;
const DIRECT_SCAN_DOCUMENTS: i64 = 512;
const DIRECT_SCAN_BYTES: i64 = 1024 * 1024;
const DIRECT_NEGATIVE_SESSIONS: usize = 16;

static SESSION_SIZE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT count(*)<=?4 AND COALESCE(sum(bytes),0)<=?5 FROM (SELECT CASE WHEN x.entry_index IS NULL THEN 0 WHEN x.text_start>=e.tail_start THEN octet_length(e.text_tail) ELSE octet_length(e.text)+octet_length(e.text_tail) END AS bytes FROM search_documents x {ENTRY_JOIN} WHERE x.namespace=?1 AND x.agent=?2 AND x.id=?3 LIMIT (?4+1))"
    )
});

fn session_documents_sql(source: &str) -> String {
    format!(
        "SELECT x.entry_index,x.kind,CASE WHEN x.text_start>=e.tail_start THEN e.text_tail ELSE e.text||e.text_tail END,CASE WHEN x.entry_index IS NULL THEN t.metadata END,e.role,CASE WHEN x.text_start>=e.tail_start THEN x.text_start-e.tail_start ELSE x.text_start END,e.timestamp,e.automated FROM {source} {SESSION_JOIN} {ENTRY_JOIN} {VISIBLE} AND x.agent=?2 AND x.id=?3 AND {} ORDER BY x.entry_index,x.document_id",
        kind_filter(4)
    )
}

static SESSION_SCAN_SQL: LazyLock<String> =
    LazyLock::new(|| session_documents_sql("search_documents x INDEXED BY documents_session"));
static SESSION_IDS_SQL: LazyLock<String> = LazyLock::new(|| {
    session_documents_sql("json_each(?5) j CROSS JOIN search_documents x ON x.document_id=j.value")
});

pub(crate) enum Prefilter {
    All,
    Candidates(BTreeMap<SessionKey, Vec<i64>>),
    ScanCandidates(BTreeSet<SessionKey>),
}

#[derive(Default)]
pub(crate) struct CandidateTerms<'a> {
    pub(crate) positive: &'a [&'a str],
    pub(crate) negative: &'a [&'a str],
    pub(crate) live: &'a [SessionKey],
}

#[derive(Clone, Copy)]
pub(crate) enum Documents<'a> {
    All,
    Only(&'a [i64]),
}

impl Prefilter {
    pub(crate) fn documents(&self, key: &SessionKey) -> Option<Documents<'_>> {
        match self {
            Self::All => Some(Documents::All),
            Self::Candidates(found) => found.get(key).map(|ids| Documents::Only(ids)),
            Self::ScanCandidates(found) => found.contains(key).then_some(Documents::All),
        }
    }
}

fn collect_candidate(row: &Row<'_>, found: &mut BTreeMap<SessionKey, Vec<i64>>) -> Result<()> {
    if let Some(agent) = row.get::<_, Option<String>>(0)? {
        found
            .entry(SessionKey {
                agent: agent.parse()?,
                id: row.get(1)?,
            })
            .or_default()
            .push(row.get(2)?);
    }
    Ok(())
}

// Changing what this writes requires bumping schema::VERSION.
fn fts_text(text: &str) -> String {
    if text.is_ascii() {
        return text.to_ascii_lowercase();
    }
    text.chars()
        .map(|ch| match ch {
            '\u{212A}' => 'k',
            '\u{017F}' => 's',
            other => other.to_ascii_lowercase(),
        })
        .collect()
}

fn candidate_phrase(literal: &str) -> Option<String> {
    (literal.is_ascii() && literal.len() >= 3 && !literal.contains('\0'))
        .then(|| format!("\"{}\"", literal.to_ascii_lowercase().replace('"', "\"\"")))
}

fn candidate_expression(literals: &[&str]) -> Option<String> {
    if literals.is_empty() {
        return None;
    }
    let phrases = literals
        .iter()
        .map(|literal| candidate_phrase(literal))
        .collect::<Option<BTreeSet<_>>>()?;
    Some(phrases.into_iter().collect::<Vec<_>>().join(" OR "))
}

pub(super) fn encode<T: serde::Serialize>(value: &T) -> Result<String> {
    Ok(serde_json::to_string(value)?)
}

fn decode<T: serde::de::DeserializeOwned>(value: &str) -> Result<T> {
    Ok(serde_json::from_str(value)?)
}

/// Answers if the session cannot be read now.
pub(super) struct StoredResult {
    pub(super) session: Session,
    pub(super) diagnostics: Vec<Diagnostic>,
}

#[derive(Default)]
pub(super) struct ReusedMatches {
    by_source: BTreeMap<String, String>,
    by_policy: BTreeMap<String, crate::Exclusions>,
}

impl ReusedMatches {
    fn insert(
        &mut self,
        source: String,
        policy: String,
        matched: impl FnOnce() -> crate::Exclusions,
    ) {
        self.by_policy.entry(policy.clone()).or_insert_with(matched);
        self.by_source.insert(source, policy);
    }

    pub(super) fn take_for(&mut self, source: &str) -> Option<crate::Exclusions> {
        let policy = self.by_source.remove(source)?;
        self.by_policy.remove(&policy)
    }
}

#[derive(Default)]
pub(super) struct Cached {
    pub discovery: DiscoveryCache,
    pub links: BTreeMap<PathBuf, ConversationLinks>,
    diagnostics: BTreeMap<String, Vec<Diagnostic>>,
    /// Rows that an older reader stored as partial. They stay until they have been read again.
    outdated: BTreeMap<String, CachedSource>,
    /// Rows of another list that need a complete inventory.
    cross_policy: BTreeSet<String>,
    /// Rows of a list with entries that the active one lacks.
    uncovered: BTreeSet<String>,
    /// Matched exclusions carried from reused parentless Antigravity rows.
    pub(super) reused_matched: ReusedMatches,
}

impl Cached {
    pub(super) const fn lookup(&self) -> Lookup<'_> {
        Lookup::new(&self.discovery, &self.links)
    }

    /// Also collects the links that are not stored yet.
    pub(super) fn collecting_lookup(&self) -> Lookup<'_> {
        self.lookup().collecting()
    }

    pub(super) fn allows_cross_policy(&self, source: &str, complete: bool) -> bool {
        complete || !self.cross_policy.contains(source)
    }

    /// Whether a row can be served when discovery does not return its source to compare it with.
    pub(super) fn serves_unseen(&self, source: &str, complete: bool) -> bool {
        self.discovery.by_source.contains_key(source)
            && !self.uncovered.contains(source)
            && self.allows_cross_policy(source, complete)
    }

    pub(super) fn reusable(&self, raw: &RawSession, complete: bool) -> bool {
        self.allows_cross_policy(&raw.source, complete)
            && super::refresh::reusable(raw, &self.discovery)
    }

    fn insert(&mut self, source: String, row: CachedSource, partial: bool) {
        let rows = if read_by_older_reader(&row, partial) {
            &mut self.outdated
        } else {
            &mut self.discovery.by_source
        };
        rows.insert(source, row);
    }

    /// Whether only the older reader keeps the row from being reused.
    pub(super) fn is_outdated(&self, raw: &RawSession, complete: bool) -> bool {
        self.allows_cross_policy(&raw.source, complete)
            && self
                .outdated
                .get(&raw.source)
                .is_some_and(|cached| super::refresh::unchanged(raw, cached))
    }

    pub(super) fn stored_result(
        &self,
        raw: &RawSession,
        session: Session,
        complete: bool,
    ) -> Option<StoredResult> {
        self.is_outdated(raw, complete).then(|| StoredResult {
            session,
            diagnostics: self.diagnostics_of(&raw.source),
        })
    }

    pub(super) fn diagnostics_of(&self, source: &str) -> Vec<Diagnostic> {
        self.diagnostics.get(source).cloned().unwrap_or_default()
    }

    pub(super) fn resume_state(
        &self,
        raw: &RawSession,
        recheck: &BTreeMap<String, CachedSource>,
        complete: bool,
    ) -> Option<crate::sources::AppendState> {
        self.allows_cross_policy(&raw.source, complete)
            .then(|| super::refresh::resume_state(raw, &self.discovery, recheck))
            .flatten()
    }
}

pub(super) fn empty_policy() -> &'static str {
    static EMPTY: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        super::policy_hash(&crate::Exclusions::default())
            .expect("serializing empty exclusions cannot fail")
    });
    &EMPTY
}

pub(super) fn policy_covers(current: &crate::Exclusions, previous: &crate::Exclusions) -> bool {
    if previous.is_empty() {
        return true;
    }
    current.covers(previous)
        && matches!(
            (
                super::policy_hash(&current.clone().union(previous.clone())),
                super::policy_hash(current),
            ),
            (Ok(both), Ok(alone)) if both == alone
        )
}

pub(super) fn record_policy(connection: &Connection, exclusions: &crate::Exclusions) -> Result<()> {
    if exclusions.is_empty() {
        return Ok(());
    }
    let policy = super::policy_hash(exclusions)?;
    connection.execute(
        "INSERT OR IGNORE INTO policies(policy,exclusions) VALUES(?1,?2)",
        params![policy, encode(exclusions)?],
    )?;
    Ok(())
}

pub(super) fn prune_policies(connection: &Connection) -> Result<()> {
    connection.execute(
        "DELETE FROM policies WHERE NOT EXISTS (SELECT 1 FROM sources WHERE sources.policy = policies.policy)",
        [],
    )?;
    Ok(())
}

pub(super) fn record_policy_matches(
    connection: &Connection,
    namespace: &str,
    policy: &str,
    list: &crate::Exclusions,
    matched: &crate::Exclusions,
) -> Result<()> {
    if list.is_empty() || !policy_covers(list, matched) {
        return Ok(());
    }
    connection.execute(
        "INSERT INTO policy_matches(namespace,policy,matched) VALUES(?1,?2,?3)
         ON CONFLICT(namespace,policy) DO UPDATE SET matched=excluded.matched",
        params![namespace, policy, encode(matched)?],
    )?;
    Ok(())
}

pub(super) fn prune_policy_matches(connection: &Connection) -> Result<()> {
    if schema::has_table(connection, "policy_matches")? {
        connection.execute(
            "DELETE FROM policy_matches WHERE NOT EXISTS (
                 SELECT 1 FROM sources
                 WHERE sources.namespace = policy_matches.namespace
                   AND sources.agent = ?1
                   AND sources.policy = policy_matches.policy
             )",
            [Agent::Antigravity.as_str()],
        )?;
    }
    Ok(())
}

pub(super) fn policy_matched(
    connection: &Connection,
    namespace: &str,
    policy: &str,
    list: &crate::Exclusions,
) -> Result<crate::Exclusions> {
    if !schema::has_table(connection, "policy_matches")? {
        return Ok(list.clone());
    }
    let stored: Option<String> = connection
        .query_row(
            "SELECT matched FROM policy_matches WHERE namespace=?1 AND policy=?2",
            params![namespace, policy],
            |row| row.get(0),
        )
        .optional()?;
    Ok(stored
        .as_deref()
        .and_then(|json| serde_json::from_str::<crate::Exclusions>(json).ok())
        .filter(|matched| policy_covers(list, matched))
        .unwrap_or_else(|| list.clone()))
}

pub(super) fn stored_policy(
    connection: &Connection,
    policy: &str,
) -> Result<Option<crate::Exclusions>> {
    if !schema::has_policies(connection)? {
        return Ok(None);
    }
    let stored: Option<String> = connection
        .query_row(
            "SELECT exclusions FROM policies WHERE policy=?1",
            [policy],
            |row| row.get(0),
        )
        .optional()?;
    Ok(stored
        .as_deref()
        .and_then(|json| serde_json::from_str::<crate::Exclusions>(json).ok())
        .filter(|list| super::policy_hash(list).is_ok_and(|hash| hash == policy)))
}

/// From the list that a stored row was last read or kept under to the active one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ListChange {
    /// There was no list before.
    First,
    Grown,
    /// Entries are gone. Others can be new.
    Reduced,
    Cleared,
}

struct PolicyMatches {
    matched: crate::Exclusions,
    masked: bool,
}

struct EarlierLists<'a> {
    connection: &'a Connection,
    current: &'a crate::Exclusions,
    memo: BTreeMap<String, Option<ListChange>>,
    matches: BTreeMap<(String, String), PolicyMatches>,
}

impl<'a> EarlierLists<'a> {
    const fn new(connection: &'a Connection, current: &'a crate::Exclusions) -> Self {
        Self {
            connection,
            current,
            memo: BTreeMap::new(),
            matches: BTreeMap::new(),
        }
    }

    /// `None` if the earlier list is not known.
    fn change_from(&mut self, policy: &str) -> Result<Option<ListChange>> {
        if let Some(&change) = self.memo.get(policy) {
            return Ok(change);
        }
        let change = if policy == empty_policy() {
            Some(ListChange::First)
        } else {
            stored_policy(self.connection, policy)?.map(|earlier| {
                if self.current.is_empty() {
                    ListChange::Cleared
                } else if policy_covers(self.current, &earlier) {
                    ListChange::Grown
                } else {
                    ListChange::Reduced
                }
            })
        };
        self.memo.insert(policy.to_owned(), change);
        Ok(change)
    }

    fn antigravity_matches(&mut self, namespace: &str, policy: &str) -> Result<&PolicyMatches> {
        let key = (namespace.to_owned(), policy.to_owned());
        if !self.matches.contains_key(&key) {
            let entry = if policy == empty_policy() {
                PolicyMatches {
                    matched: crate::Exclusions::default(),
                    masked: false,
                }
            } else {
                let list = if policy == super::policy_hash(self.current)? {
                    Some(self.current.clone())
                } else {
                    stored_policy(self.connection, policy)?
                };
                match list {
                    Some(list) => {
                        let matched = policy_matched(self.connection, namespace, policy, &list)?;
                        let masked = !policy_covers(self.current, &matched);
                        PolicyMatches { matched, masked }
                    }
                    None => PolicyMatches {
                        matched: crate::Exclusions::default(),
                        masked: true,
                    },
                }
            };
            self.matches.insert(key.clone(), entry);
        }
        Ok(self.matches.get(&key).expect("inserted above"))
    }
}

#[derive(Clone, Copy)]
struct AntigravityRow<'a> {
    source: &'a str,
    dependencies: &'a [PathBuf],
    parent: Option<&'a str>,
    /// Partial and without a single entry.
    textless: bool,
}

impl AntigravityRow<'_> {
    /// An archived copy is a single file. Its parent comes from the shared summaries, which are not
    /// among its dependencies.
    fn archived(&self) -> bool {
        self.dependencies == [Path::new(self.source)]
    }

    fn has_hidden_parent(
        &self,
        matcher: Option<&MultiMatcher<'_>>,
        namespace: &str,
        staging: &Path,
        resolver: &mut StoreResolver,
    ) -> bool {
        self.parent.zip(matcher).is_some_and(|(parent, matcher)| {
            let store = resolver.resolve_in(matcher, namespace, Path::new(self.source));
            !matcher
                .matching_in(store, &links::conversation(parent.into()))
                .is_empty()
                || self.archived() && matcher.hides_antigravity_summaries(staging)
        })
    }

    /// Whether the change of the list has no effect that the dependencies and the fingerprint do not
    /// show. A hidden parent and an incomplete inventory are for the caller to check.
    fn independent_of(&self, change: ListChange, masked: bool) -> bool {
        // With a list, a conversation without readable ancestry is stored without its text.
        if self.textless && change != ListChange::First {
            return false;
        }
        if self.archived() {
            // Only a run with a list looks up the parent. A copy from a run without one is kept
            // without it, or the first list would read every archived copy again.
            return if self.parent.is_some() {
                change != ListChange::Cleared
            } else {
                change != ListChange::Reduced
            };
        }
        // A parent from either the database or shared summaries is hidden without a trace.
        self.parent.is_some() || !masked
    }
}

fn hidden_conversations<'a>(
    connection: &Connection,
    namespace: &str,
    exclusions: &crate::Exclusions,
    matcher: &MultiMatcher<'_>,
    rows: impl IntoIterator<Item = &'a links::Row>,
    stores: &mut StoreResolver,
) -> Result<Hidden> {
    let store = |_: &str, path: &Path| {
        stores
            .resolve_in(matcher, namespace, path)
            .map(Path::to_path_buf)
    };
    Ok(Lineages::load(connection, Some(namespace), rows, store)?.hidden(exclusions))
}

fn decode_cached_source(
    key: SessionKey,
    dependencies: Vec<PathBuf>,
    fingerprint: &str,
    state: Option<&str>,
) -> Result<CachedSource> {
    Ok(CachedSource {
        key,
        dependencies,
        fingerprint: decode(fingerprint)?,
        state: state.and_then(decode_state),
    })
}

const PARSED_SOURCES: &str = "FROM sources s JOIN sessions t ON t.namespace=s.namespace AND t.agent=s.agent AND t.id=s.id AND t.source=s.source \
     WHERE s.namespace=?1 AND s.agent=?2 AND s.status IN (?3,?4)";

/// The last two columns are for Antigravity rows of another list: the parent and
/// `AntigravityRow::textless`.
fn cache_sql(agent: Agent) -> String {
    let antigravity = if agent == Agent::Antigravity {
        "json_extract(t.metadata,'$.parent.id'),\
         s.policy<>?5 AND s.status=?4 AND NOT EXISTS(SELECT 1 FROM entries e WHERE e.namespace=t.namespace AND e.agent=t.agent AND e.id=t.id AND e.source=t.source)"
    } else {
        "NULL,0"
    };
    format!(
        "SELECT s.id,s.source,s.dependencies,s.fingerprint,s.state,s.diagnostics,s.policy,s.policy<>?5,s.status=?4,{antigravity} \
         {PARSED_SOURCES} AND s.recheck=0"
    )
}

#[cfg(test)]
pub(super) fn cache(connection: &Connection, index: &IndexSession, agent: Agent) -> Result<Cached> {
    cache_with(connection, index, agent, index.unpinned_matcher().as_ref())
}

pub(super) fn cache_with(
    connection: &Connection,
    index: &IndexSession,
    agent: Agent,
    matcher: Option<&MultiMatcher<'_>>,
) -> Result<Cached> {
    let namespace = index.namespace_for(agent);
    let exclusions = &index.context.exclusions;
    let mut lists = EarlierLists::new(connection, exclusions);
    let mut hidden = Hidden::default();
    let mut resolver = StoreResolver::default();
    let links = load_cache_links(
        connection,
        index,
        agent,
        namespace,
        matcher,
        &mut hidden,
        &mut resolver,
    )?;
    let mut statement = connection.prepare(&cache_sql(agent))?;
    let mut rows = statement.query(params![
        namespace,
        agent.as_str(),
        SourceStatus::Fresh.as_str(),
        SourceStatus::Partial.as_str(),
        index.policy,
    ])?;
    let mut cached = Cached::default();
    while let Some(row) = rows.next()? {
        let source: String = row.get(1)?;
        let dependencies: Vec<PathBuf> = decode(&row.get::<_, String>(2)?)?;
        let diagnostics: Vec<Diagnostic> = decode(&row.get::<_, String>(5)?)?;
        let policy: String = row.get(6)?;
        let other_list: bool = row.get(7)?;
        let parent: Option<String> = (agent == Agent::Antigravity)
            .then(|| row.get(9))
            .transpose()?
            .flatten();
        if other_list {
            let Some(change) = lists.change_from(&policy)? else {
                continue;
            };
            if matches!(change, ListChange::Reduced | ListChange::Cleared) {
                cached.uncovered.insert(source.clone());
            }
            let stored = AntigravityRow {
                source: &source,
                dependencies: &dependencies,
                parent: parent.as_deref(),
                textless: agent == Agent::Antigravity && row.get(10)?,
            };
            if !admits_other_list(
                index,
                agent,
                (&policy, change, stored, &diagnostics),
                matcher,
                &mut lists,
                &mut resolver,
            )? {
                continue;
            }
        }
        let key = SessionKey {
            agent,
            id: row.get(0)?,
        };
        if matcher.is_some_and(|m| !m.matching(&key, &dependencies).is_empty()) {
            continue;
        }
        if index.checks_ancestry(agent) {
            let store = matcher
                .and_then(|matcher| resolver.resolve_in(matcher, namespace, Path::new(&source)));
            if !hidden.matching(namespace, store, &key.id)?.is_empty() {
                continue;
            }
        }
        let entry = decode_cached_source(
            key,
            dependencies,
            &row.get::<_, String>(3)?,
            row.get::<_, Option<String>>(4)?.as_deref(),
        )?;
        if !diagnostics.is_empty() {
            cached.diagnostics.insert(source.clone(), diagnostics);
        }
        if other_list && agent == Agent::Antigravity && matcher.is_some() {
            cached.cross_policy.insert(source.clone());
        }
        if agent == Agent::Antigravity && parent.is_none() && !exclusions.is_empty() {
            let hits = &lists.antigravity_matches(namespace, &policy)?.matched;
            if !hits.is_empty() {
                cached
                    .reused_matched
                    .insert(source.clone(), policy, || hits.clone());
            }
        }
        cached.insert(source, entry, row.get(8)?);
    }
    cached.links = links.unwrap_or_default();
    Ok(cached)
}

fn load_cache_links(
    connection: &Connection,
    index: &IndexSession,
    agent: Agent,
    namespace: &str,
    matcher: Option<&MultiMatcher<'_>>,
    hidden: &mut Hidden,
    resolver: &mut StoreResolver,
) -> Result<Option<BTreeMap<PathBuf, ConversationLinks>>> {
    let Some(matcher) = matcher.filter(|_| agent == Agent::Antigravity) else {
        return Ok(None);
    };
    let stored = links::rows(connection, Some(namespace))?;
    if index.checks_ancestry(agent) {
        *hidden = hidden_conversations(
            connection,
            namespace,
            &index.context.exclusions,
            matcher,
            &stored,
            resolver,
        )?;
    }
    Ok(Some(links::by_database(stored)))
}

fn admits_other_list(
    index: &IndexSession,
    agent: Agent,
    (policy, change, stored, diagnostics): (&str, ListChange, AntigravityRow<'_>, &[Diagnostic]),
    matcher: Option<&MultiMatcher<'_>>,
    lists: &mut EarlierLists<'_>,
    resolver: &mut StoreResolver,
) -> Result<bool> {
    if diagnostics
        .iter()
        .any(|diagnostic| names_listed_file(diagnostic, matcher))
    {
        return Ok(false);
    }
    if agent != Agent::Antigravity {
        return Ok(true);
    }
    let namespace = index.namespace_for(agent);
    let masked = lists.antigravity_matches(namespace, policy)?.masked;
    Ok(
        !stored.has_hidden_parent(matcher, namespace, &index.staging.path, resolver)
            && stored.independent_of(change, masked),
    )
}

fn names_listed_file(diagnostic: &Diagnostic, matcher: Option<&MultiMatcher<'_>>) -> bool {
    diagnostic
        .source
        .as_deref()
        .zip(matcher)
        .is_some_and(|(source, matcher)| {
            !super::scrub::diagnostic_path_matches(source, matcher).is_empty()
        })
}

pub(super) fn rechecked(
    connection: &Connection,
    index: &IndexSession,
    agent: Agent,
) -> Result<BTreeMap<String, CachedSource>> {
    let mut statement = connection.prepare(&format!(
        "SELECT s.id,s.source,s.dependencies,s.fingerprint,s.state,s.policy {PARSED_SOURCES} AND s.recheck=1"
    ))?;
    let mut rows = statement.query(params![
        index.namespace_for(agent),
        agent.as_str(),
        SourceStatus::Fresh.as_str(),
        SourceStatus::Partial.as_str(),
    ])?;
    let mut lists = EarlierLists::new(connection, &index.context.exclusions);
    let mut by_source = BTreeMap::new();
    while let Some(row) = rows.next()? {
        let policy: String = row.get(5)?;
        if policy != index.policy && lists.change_from(&policy)?.is_none() {
            continue;
        }
        let source: String = row.get(1)?;
        let cached = decode_cached_source(
            SessionKey {
                agent,
                id: row.get(0)?,
            },
            decode(&row.get::<_, String>(2)?)?,
            &row.get::<_, String>(3)?,
            row.get::<_, Option<String>>(4)?.as_deref(),
        )?;
        by_source.insert(source, cached);
    }
    Ok(by_source)
}

pub(super) fn next_generation(
    connection: &Connection,
    namespace: &str,
    agent: Agent,
) -> Result<i64> {
    connection.execute("INSERT INTO refresh_runs(namespace,agent,generation,status,diagnostics) VALUES(?1,?2,1,'incomplete','[]') ON CONFLICT(namespace,agent) DO UPDATE SET generation=generation+1,status='incomplete',diagnostics='[]'", (namespace, agent.to_string()))?;
    Ok(connection.query_row(
        "SELECT generation FROM refresh_runs WHERE namespace=?1 AND agent=?2",
        (namespace, agent.to_string()),
        |r| r.get(0),
    )?)
}

pub(super) fn discovery_failed(
    connection: &Connection,
    namespace: &str,
    agent: Agent,
    diagnostics: &[Diagnostic],
    seq: i64,
) -> Result<()> {
    connection.execute("INSERT INTO refresh_runs(namespace,agent,generation,status,diagnostics,published,published_seq) VALUES(?1,?2,0,'incomplete',?3,0,?4) ON CONFLICT(namespace,agent) DO UPDATE SET status='incomplete',diagnostics=excluded.diagnostics,published_seq=excluded.published_seq", (namespace, agent.to_string(), encode(&diagnostics)?, seq))?;
    Ok(())
}

pub(super) fn begin_run(connection: &mut Connection) -> Result<i64> {
    let transaction = connection.transaction()?;
    let seq: i64 = transaction.query_row(
        "UPDATE settings SET refresh_seq=refresh_seq+1 WHERE id=1 RETURNING refresh_seq",
        [],
        |r| r.get(0),
    )?;
    schema::advance_secure_written(&transaction, seq - 1, seq)?;
    transaction.commit()?;
    Ok(seq)
}

pub(super) fn published(
    connection: &Connection,
    namespaces: &lock::Namespaces,
    agents: &BTreeSet<Agent>,
    since: i64,
) -> Result<Option<Vec<Diagnostic>>> {
    let mut statement = connection.prepare("SELECT diagnostics FROM refresh_runs WHERE namespace=?1 AND agent=?2 AND published=generation AND published_seq>?3")?;
    let mut diagnostics = Vec::new();
    for agent in agents {
        let mut rows = statement.query(params![
            namespaces.for_agent(*agent),
            agent.to_string(),
            since
        ])?;
        let Some(row) = rows.next()? else {
            return Ok(None);
        };
        diagnostics.extend(decode::<Vec<Diagnostic>>(&row.get::<_, String>(0)?)?);
    }
    Ok(Some(diagnostics))
}

pub(super) fn has_published(
    connection: &Connection,
    namespace: &str,
    agent: Agent,
) -> Result<bool> {
    Ok(connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM refresh_runs WHERE namespace=?1 AND agent=?2 AND published>=1)",
        (namespace, agent.to_string()),
        |r| r.get(0),
    )?)
}

pub(super) fn throughput(
    connection: &Connection,
    agent: Agent,
    coverage: Coverage,
) -> Result<Option<(u64, u64)>> {
    Ok(connection
        .query_row(
            "SELECT bytes,micros FROM throughput WHERE agent=?1 AND coverage=?2",
            [agent.to_string(), coverage.as_str().to_owned()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
}

pub(super) fn observe(
    connection: &Connection,
    agent: Agent,
    coverage: Coverage,
    bytes: u64,
    micros: u64,
) -> Result<()> {
    connection.execute("INSERT INTO throughput(agent,coverage,bytes,micros) VALUES(?1,?2,?3,?4) ON CONFLICT(agent,coverage) DO UPDATE SET bytes=bytes+excluded.bytes,micros=micros+excluded.micros", params![agent.to_string(), coverage.as_str(), bytes, micros])?;
    Ok(())
}

pub(super) fn carry_forward(
    connection: &Connection,
    namespace: &str,
    agent: Agent,
    generation: i64,
    seen: &BTreeSet<String>,
) -> Result<()> {
    connection.execute("UPDATE sources SET generation=?1 WHERE namespace=?2 AND agent=?3 AND status IN (?5,?6) AND generation>=COALESCE((SELECT published FROM refresh_runs WHERE namespace=?2 AND agent=?3),0) AND source NOT IN (SELECT value FROM json_each(?4))", params![generation, namespace, agent.as_str(), encode(seen)?, SourceStatus::Fresh.as_str(), SourceStatus::Partial.as_str()])?;
    Ok(())
}

pub(super) fn keep_reused(
    connection: &Connection,
    namespace: &str,
    policy: &str,
    agent: Agent,
    generation: i64,
    reused: &BTreeSet<String>,
) -> Result<()> {
    if reused.is_empty() {
        return Ok(());
    }
    connection.execute(
        "UPDATE sources SET generation=?1,policy=?2 WHERE namespace=?3 AND agent=?4 AND NOT recheck AND status IN (?6,?7) AND source IN (SELECT value FROM json_each(?5))",
        params![
            generation,
            policy,
            namespace,
            agent.as_str(),
            encode(reused)?,
            SourceStatus::Fresh.as_str(),
            SourceStatus::Partial.as_str()
        ],
    )?;
    Ok(())
}

pub(super) struct DroppedRow {
    pub(super) key: SessionKey,
    pub(super) dependencies: Vec<PathBuf>,
    pub(super) unseen_source: Option<String>,
}

pub(super) fn unlisted(
    connection: &Connection,
    namespace: &str,
    agent: Agent,
    generation: i64,
) -> Result<Vec<DroppedRow>> {
    let mut statement = connection.prepare_cached(
        "SELECT id,source,dependencies FROM sources
         WHERE namespace=?1 AND agent=?2 AND generation<>?3
         UNION ALL
         SELECT t.id,t.source,s.dependencies FROM sources s
         JOIN sessions t ON t.namespace=s.namespace AND t.agent=s.agent AND t.source=s.source
         WHERE s.namespace=?1 AND s.agent=?2 AND s.generation<>?3 AND t.id<>s.id",
    )?;
    let mut rows = statement.query(params![namespace, agent.as_str(), generation])?;
    let mut dropped = Vec::new();
    while let Some(row) = rows.next()? {
        dropped.push(DroppedRow {
            key: SessionKey {
                agent,
                id: row.get(0)?,
            },
            unseen_source: Some(row.get(1)?),
            dependencies: decode(&row.get::<_, String>(2)?)?,
        });
    }
    Ok(dropped)
}

pub(super) fn remove_unlisted(
    connection: &Connection,
    namespace: &str,
    agent: Agent,
    generation: i64,
) -> Result<u64> {
    Ok(connection.execute(
        "DELETE FROM sources WHERE namespace=?1 AND agent=?2 AND generation<>?3",
        params![namespace, agent.as_str(), generation],
    )? as u64)
}

pub(super) fn delete_source(
    connection: &Connection,
    namespace: &str,
    agent: Agent,
    source: &str,
) -> Result<()> {
    connection.execute(
        "DELETE FROM sources WHERE namespace=?1 AND agent=?2 AND source=?3",
        params![namespace, agent.as_str(), source],
    )?;
    Ok(())
}

pub(super) fn retain_diagnostics(
    connection: &Connection,
    keep: impl Fn(&str, &Diagnostic) -> Result<bool>,
) -> Result<()> {
    let runs = connection
        .prepare("SELECT namespace,agent,diagnostics FROM refresh_runs")?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
        .collect::<std::result::Result<Vec<(String, String, String)>, _>>()?;
    for (namespace, agent, stored) in runs {
        let mut kept = Vec::new();
        for diagnostic in decode::<Vec<Diagnostic>>(&stored)? {
            if keep(&namespace, &diagnostic)? {
                kept.push(diagnostic);
            }
        }
        connection.execute(
            "UPDATE refresh_runs SET diagnostics=?1 WHERE namespace=?2 AND agent=?3",
            params![encode(&kept)?, namespace, agent],
        )?;
    }
    Ok(())
}

pub(super) fn publish_run(
    connection: &Connection,
    namespace: &str,
    agent: Agent,
    complete: bool,
    diagnostics: &[Diagnostic],
    seq: i64,
) -> Result<()> {
    connection.execute(
        "UPDATE refresh_runs SET status=?1,diagnostics=?2,published=generation,published_seq=?3 WHERE namespace=?4 AND agent=?5",
        params![
            if complete { "complete" } else { "incomplete" },
            encode(&diagnostics)?,
            seq,
            namespace,
            agent.as_str()
        ],
    )?;
    Ok(())
}

pub(super) fn source(
    connection: &Connection,
    index: &IndexSession,
    raw: &RawSession,
    status: SourceStatus,
    diagnostics: &[Diagnostic],
    generation: i64,
    state: Option<&SourceState>,
) -> Result<()> {
    connection.execute("INSERT INTO sources(namespace,agent,source,id,dependencies,fingerprint,status,recheck,diagnostics,generation,state,policy) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12) ON CONFLICT(namespace,agent,source) DO UPDATE SET id=excluded.id,dependencies=excluded.dependencies,fingerprint=excluded.fingerprint,status=excluded.status,recheck=excluded.recheck,diagnostics=excluded.diagnostics,generation=excluded.generation,state=excluded.state,policy=excluded.policy",
        params![index.namespace_for(raw.key.agent),raw.key.agent.as_str(),raw.source,raw.key.id,encode(&raw.dependencies)?,encode(&raw.fingerprint)?,status.as_str(),status.recheck(),encode(&diagnostics)?,generation,state.map(encode_state).transpose()?,index.policy])?;
    Ok(())
}

/// Rows that `delete_session` will drop because they match only the ID or only the source.
/// Must be called before `store::source` overwrites `sources.dependencies` for `raw.source`.
pub(super) fn replaced(
    connection: &Connection,
    namespace: &str,
    raw: &RawSession,
) -> Result<Vec<DroppedRow>> {
    let mut statement = connection.prepare_cached(
        "SELECT t.id,t.source,COALESCE(s.dependencies,'[]') FROM sessions t
         LEFT JOIN sources s ON s.namespace=t.namespace AND s.agent=t.agent AND s.source=t.source
         WHERE t.namespace=?1 AND t.agent=?2 AND t.id=?3 AND t.source<>?4
         UNION ALL
         SELECT t.id,t.source,COALESCE(s.dependencies,'[]') FROM sessions t
         LEFT JOIN sources s ON s.namespace=t.namespace AND s.agent=t.agent AND s.source=t.source
         WHERE t.namespace=?1 AND t.agent=?2 AND t.source=?4 AND t.id<>?3",
    )?;
    let mut rows = statement.query(params![
        namespace,
        raw.key.agent.as_str(),
        raw.key.id,
        raw.source
    ])?;
    let mut dropped = Vec::new();
    while let Some(row) = rows.next()? {
        let source: String = row.get(1)?;
        let unseen_source = (source != raw.source).then_some(source);
        dropped.push(DroppedRow {
            key: SessionKey {
                agent: raw.key.agent,
                id: row.get(0)?,
            },
            dependencies: decode(&row.get::<_, String>(2)?)?,
            unseen_source,
        });
    }
    Ok(dropped)
}

/// What a session adds to the full-text index.
pub(super) struct Text {
    entries: bool,
    title: Option<String>,
}

impl Text {
    pub(super) fn is_lost_in(&self, later: &Self) -> bool {
        self.entries && !later.entries || self.title.is_some() && self.title != later.title
    }
}

pub(super) fn text(connection: &Connection, namespace: &str, raw: &RawSession) -> Result<Text> {
    Ok(connection
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM entries WHERE namespace=?1 AND agent=?2 AND id=?3),
               (SELECT json_extract(t.metadata,'$.title') FROM search_documents d
                JOIN sessions t ON t.namespace=d.namespace AND t.agent=d.agent AND t.id=d.id
                WHERE d.namespace=?1 AND d.agent=?2 AND d.id=?3 AND d.kind='title')",
        )?
        .query_row(
            params![namespace, raw.key.agent.as_str(), raw.key.id],
            |row| {
                Ok(Text {
                    entries: row.get(0)?,
                    title: row.get(1)?,
                })
            },
        )?)
}

pub(super) struct Judged {
    list: crate::Exclusions,
    matched: crate::Exclusions,
}

impl Judged {
    pub(super) fn judges_unconditionally(&self, key: &SessionKey) -> bool {
        let Ok(alone) = crate::Exclusions::new([key.clone()].into(), []) else {
            return false;
        };
        self.list.lists(key) && self.matched.without(&alone).is_empty()
    }
}

/// The list under which the stored text of a session was last read or kept, and the subset of it
/// that matched during that complete Antigravity inventory. A failed read replaces the policy, but
/// not the text.
pub(super) fn judged_under(
    connection: &Connection,
    namespace: &str,
    raw: &RawSession,
) -> Result<Option<Judged>> {
    let policy: Option<String> = connection
        .prepare_cached(
            "SELECT policy FROM sources
             WHERE namespace=?1 AND agent=?2 AND source=?3 AND id=?4 AND status IN (?5,?6)",
        )?
        .query_row(
            params![
                namespace,
                raw.key.agent.as_str(),
                raw.source,
                raw.key.id,
                SourceStatus::Fresh.as_str(),
                SourceStatus::Partial.as_str()
            ],
            |row| row.get(0),
        )
        .optional()?;
    let Some(policy) = policy else {
        return Ok(None);
    };
    let Some(list) = stored_policy(connection, &policy)? else {
        return Ok(None);
    };
    let matched = policy_matched(connection, namespace, &policy, &list)?;
    Ok(Some(Judged { list, matched }))
}

pub(super) fn delete_session(
    connection: &Connection,
    namespace: &str,
    raw: &RawSession,
) -> Result<usize> {
    Ok(connection.execute(
        "DELETE FROM sessions WHERE namespace=?1 AND agent=?2 AND (id=?3 OR source=?4)",
        params![namespace, raw.key.agent.as_str(), raw.key.id, raw.source],
    )?)
}

#[derive(Clone, Copy)]
struct Owner<'a> {
    namespace: &'a str,
    agent: &'a str,
    id: &'a str,
    source: &'a str,
}

impl<'a> Owner<'a> {
    const fn of(namespace: &'a str, raw: &'a RawSession) -> Self {
        Self {
            namespace,
            agent: raw.key.agent.as_str(),
            id: raw.key.id.as_str(),
            source: raw.source.as_str(),
        }
    }
}

struct OwnerColumns {
    namespace: String,
    agent: String,
    id: String,
    source: String,
}

impl OwnerColumns {
    fn read(row: &Row<'_>) -> Result<Self> {
        Ok(Self {
            namespace: row.get(1)?,
            agent: row.get(2)?,
            id: row.get(3)?,
            source: row.get(4)?,
        })
    }

    fn owner(&self) -> Owner<'_> {
        Owner {
            namespace: &self.namespace,
            agent: &self.agent,
            id: &self.id,
            source: &self.source,
        }
    }
}

fn identity_changed() -> Error {
    Error::InvalidArgument("source changed its session identity during parsing".into())
}

fn check_identity(raw: &RawSession, session: &Session) -> Result<()> {
    if session.key != raw.key || session.source != raw.source {
        return Err(identity_changed());
    }
    Ok(())
}

pub(super) fn entry(
    connection: &Connection,
    namespace: &str,
    raw: &RawSession,
    entry: &Entry,
    coverage: Coverage,
) -> Result<()> {
    if entry.session != raw.key {
        return Err(identity_changed());
    }
    let index = i64::try_from(entry.index)
        .map_err(|_| Error::InvalidArgument("entry index exceeds SQLite range".into()))?;
    let owner = Owner::of(namespace, raw);
    let (head, tail) = entry
        .text
        .split_at(stored_split(entry.searchable, &entry.text));
    connection.prepare_cached("INSERT INTO entries(namespace,agent,id,source,entry_index,source_id,timestamp,timestamp_raw,role,kind,subtype,tool_name,automated,searchable,tail_start,text_tail,text,origin) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18)")?
        .execute(params![namespace,owner.agent,owner.id,owner.source,index,entry.source_id,entry.timestamp,entry.timestamp_raw,entry.role,entry.kind.as_str(),entry.subtype,entry.tool_name,entry.automated,searchable_name(entry.searchable),head.len(),tail,head,entry.origin.as_str()])?;
    entry_document(
        connection,
        owner,
        index,
        coverage,
        (entry.kind, entry.subtype.as_deref(), entry.searchable),
        &entry.text,
    )
}

fn entry_document(
    connection: &Connection,
    owner: Owner<'_>,
    index: i64,
    coverage: Coverage,
    (kind, subtype, searchable): (Kind, Option<&str>, Searchable),
    text: &str,
) -> Result<()> {
    searchable_start(coverage, kind, subtype, searchable, text).map_or(Ok(()), |start| {
        document(connection, owner, Some(index), kind.as_str(), text, start)
    })
}

fn document(
    connection: &Connection,
    owner: Owner<'_>,
    index: Option<i64>,
    kind: &str,
    text: &str,
    start: usize,
) -> Result<()> {
    let slice = &text[start..];
    let text_start = i64::try_from(start)
        .map_err(|_| Error::InvalidArgument("document offset exceeds SQLite range".into()))?;
    connection.prepare_cached("INSERT INTO search_documents(namespace,agent,id,source,entry_index,kind,text_start,has_nul) VALUES(?1,?2,?3,?4,?5,?6,?7,?8)")?
        .execute(params![owner.namespace,owner.agent,owner.id,owner.source,index,kind,text_start,slice.contains('\0')])?;
    connection
        .prepare_cached("INSERT INTO search_fts(rowid,folded) VALUES(?1,?2)")?
        .execute(params![connection.last_insert_rowid(), fts_text(slice)])?;
    Ok(())
}

pub(super) fn session(
    connection: &Connection,
    namespace: &str,
    raw: &RawSession,
    session: &Session,
) -> Result<()> {
    check_identity(raw, session)?;
    connection.execute(
        "INSERT INTO sessions(namespace,agent,id,source,metadata) VALUES(?1,?2,?3,?4,?5)",
        params![
            namespace,
            raw.key.agent.to_string(),
            raw.key.id,
            raw.source,
            encode(session)?
        ],
    )?;
    title(connection, namespace, raw, session)
}

pub(super) fn truncate(
    connection: &Connection,
    namespace: &str,
    raw: &RawSession,
    from: u64,
) -> Result<()> {
    let from = i64::try_from(from)
        .map_err(|_| Error::InvalidArgument("entry index exceeds SQLite range".into()))?;
    let key = params![
        namespace,
        raw.key.agent.to_string(),
        raw.key.id,
        raw.source,
        from
    ];
    connection.execute("DELETE FROM search_documents WHERE namespace=?1 AND agent=?2 AND id=?3 AND source=?4 AND (entry_index IS NULL OR entry_index>=?5)", key)?;
    connection.execute("DELETE FROM entries WHERE namespace=?1 AND agent=?2 AND id=?3 AND source=?4 AND entry_index>=?5", key)?;
    Ok(())
}

pub(super) fn update_session(
    connection: &Connection,
    namespace: &str,
    raw: &RawSession,
    session: &Session,
) -> Result<bool> {
    check_identity(raw, session)?;
    let updated = connection.execute(
        "UPDATE sessions SET metadata=?5 WHERE namespace=?1 AND agent=?2 AND id=?3 AND source=?4",
        params![
            namespace,
            raw.key.agent.to_string(),
            raw.key.id,
            raw.source,
            encode(session)?
        ],
    )?;
    if updated == 1 {
        title(connection, namespace, raw, session)?;
    }
    Ok(updated == 1)
}

fn title(
    connection: &Connection,
    namespace: &str,
    raw: &RawSession,
    session: &Session,
) -> Result<()> {
    title_document(connection, Owner::of(namespace, raw), session)
}

fn title_document(connection: &Connection, owner: Owner<'_>, session: &Session) -> Result<()> {
    if session.title_origin == Some(TitleOrigin::Native)
        && let Some(title) = &session.title
    {
        document(connection, owner, None, "title", title, 0)?;
    }
    Ok(())
}

const REBUILD_ROWS: usize = 10_000;
const REBUILD_BYTES: usize = 64 << 20;

fn batched(
    connection: &mut Connection,
    sql: &str,
    write: &mut dyn FnMut(&Connection, &Row<'_>) -> Result<usize>,
    done: &mut dyn FnMut(u64),
) -> Result<()> {
    let mut after = i64::MIN;
    loop {
        let transaction = connection.transaction()?;
        let mut more = false;
        let mut count = 0;
        {
            let mut statement = transaction.prepare_cached(sql)?;
            let mut rows = statement.query([after])?;
            let mut bytes = 0;
            while let Some(row) = rows.next()? {
                after = row.get(0)?;
                bytes += write(&transaction, row)?;
                count += 1;
                if count >= REBUILD_ROWS || bytes >= REBUILD_BYTES {
                    more = true;
                    break;
                }
            }
        }
        transaction.commit()?;
        done(count as u64);
        if !more {
            return Ok(());
        }
    }
}

fn clear_documents(connection: &mut Connection) -> Result<()> {
    // Foreign keys and the delete trigger each disable SQLite's truncate optimization.
    connection.execute_batch("PRAGMA foreign_keys=OFF")?;
    let cleared = (|| -> Result<()> {
        let transaction = connection.transaction()?;
        transaction.execute_batch(&format!(
            "INSERT INTO search_fts(search_fts) VALUES('delete-all'); DROP TRIGGER documents_delete; DELETE FROM search_documents; {}",
            schema::DOCUMENTS_DELETE
        ))?;
        transaction.commit()?;
        Ok(())
    })();
    connection.execute_batch("PRAGMA foreign_keys=ON")?;
    cleared
}

pub(super) fn rebuild_documents(
    connection: &mut Connection,
    target: Coverage,
    progress: &mut dyn FnMut(u64, u64),
) -> Result<()> {
    let was_secure = schema::is_secure_written(connection)?;
    connection.execute(
        "UPDATE settings SET coverage_pending=?1 WHERE id=1",
        [target.as_str()],
    )?;
    let total: u64 = connection.query_row("SELECT count(*) FROM entries", [], |r| r.get(0))?;
    progress(0, total);
    clear_documents(connection)?;
    let mut rebuilt = 0u64;
    batched(
        connection,
        "SELECT rowid,namespace,agent,id,source,entry_index,kind,subtype,searchable,text||text_tail FROM entries WHERE rowid>?1 ORDER BY rowid",
        &mut |connection, row| {
            let columns = OwnerColumns::read(row)?;
            let kind = parse_kind(&row.get::<_, String>(6)?)?;
            let subtype: Option<String> = row.get(7)?;
            let searchable = parse_searchable(&row.get::<_, String>(8)?)?;
            let text: String = row.get(9)?;
            entry_document(
                connection,
                columns.owner(),
                row.get(5)?,
                target,
                (kind, subtype.as_deref(), searchable),
                &text,
            )?;
            Ok(text.len())
        },
        &mut |count| {
            rebuilt = rebuilt.saturating_add(count).min(total);
            progress(rebuilt, total);
        },
    )?;
    batched(
        connection,
        "SELECT rowid,namespace,agent,id,source,metadata FROM sessions WHERE rowid>?1 ORDER BY rowid",
        &mut |connection, row| {
            let columns = OwnerColumns::read(row)?;
            let metadata: String = row.get(5)?;
            title_document(connection, columns.owner(), &decode(&metadata)?)?;
            Ok(metadata.len())
        },
        &mut |_| {},
    )?;
    connection.execute(
        "UPDATE settings SET coverage=?1,coverage_pending=NULL WHERE id=1",
        [target.as_str()],
    )?;
    schema::reclaim(connection)?;
    if was_secure {
        schema::mark_secure_written(connection, schema::refresh_seq(connection)?)?;
    }
    Ok(())
}

fn parse_kind(kind: &str) -> Result<Kind> {
    match kind {
        "message" => Ok(Kind::Message),
        "tool" => Ok(Kind::Tool),
        "meta" => Ok(Kind::Meta),
        _ => Err(Error::InvalidArgument("entry kind is invalid".into())),
    }
}

impl IndexSession {
    fn readable(&self, agent: Agent) -> bool {
        self.refreshed.contains(&agent) || self.stale.contains(&agent)
    }

    fn ready(&self, agent: Agent) -> Result<()> {
        if !self.readable(agent) {
            return Err(Error::InvalidArgument(
                "selected agent must be refreshed by this index session before querying".into(),
            ));
        }
        Ok(())
    }

    pub fn visit_sessions(&self, emit: &mut dyn FnMut(Session) -> Result<()>) -> Result<()> {
        self.visit_sessions_with(self.matcher()?.as_ref(), emit)
    }

    pub(crate) fn visit_sessions_with(
        &self,
        matcher: Option<&MultiMatcher<'_>>,
        emit: &mut dyn FnMut(Session) -> Result<()>,
    ) -> Result<()> {
        if self.refreshed.is_empty() && self.stale.is_empty() {
            return Err(Error::InvalidArgument(
                "index must be refreshed by this index session before querying".into(),
            ));
        }
        let sql = format!(
            "SELECT x.metadata,s.dependencies,s.policy FROM sessions x {VISIBLE} AND x.agent=?2 ORDER BY x.id"
        );
        let mut statement = self.connection.prepare(&sql)?;
        let mut stores = StoreResolver::default();
        for agent in Agent::ALL {
            if !self.readable(agent) {
                continue;
            }
            let mut rows = statement.query((self.namespace_for(agent), agent.as_str()))?;
            while let Some(row) = rows.next()? {
                let session: Session = decode(&row.get::<_, String>(0)?)?;
                if !self.withholds(&session, row, matcher, &mut stores)? {
                    emit(session)?;
                }
            }
        }
        Ok(())
    }

    pub fn session(&self, key: &SessionKey) -> Result<Option<Session>> {
        Ok(self
            .session_with(key, self.matcher()?.as_ref())?
            .map(|(session, _)| session))
    }

    fn session_with_policy(&self, key: &SessionKey) -> Result<Option<(Session, bool)>> {
        self.session_with(key, self.matcher()?.as_ref())
    }

    pub(super) fn session_with(
        &self,
        key: &SessionKey,
        matcher: Option<&MultiMatcher<'_>>,
    ) -> Result<Option<(Session, bool)>> {
        self.ready(key.agent)?;
        let sql = format!(
            "SELECT x.metadata,s.dependencies,s.policy FROM sessions x {VISIBLE} AND x.agent=?2 AND x.id=?3"
        );
        let mut statement = self.connection.prepare(&sql)?;
        let mut rows = statement.query((
            self.namespace_for(key.agent),
            key.agent.to_string(),
            &key.id,
        ))?;
        let Some(row) = rows.next()? else {
            return Ok(None);
        };
        let session: Session = decode(&row.get::<_, String>(0)?)?;
        let mut stores = StoreResolver::default();
        if self.withholds(&session, row, matcher, &mut stores)? {
            return Ok(None);
        }
        let same_policy = row.get::<_, String>(2)? == self.policy;
        Ok(Some((session, same_policy)))
    }

    pub(crate) fn matcher(&self) -> Result<Option<MultiMatcher<'_>>> {
        if self.context.exclusions.is_empty() {
            return Ok(None);
        }
        self.pin()?;
        Ok(self.unpinned_matcher())
    }

    pub(super) fn unpinned_matcher(&self) -> Option<MultiMatcher<'_>> {
        let ctx = &self.context;
        if ctx.exclusions.is_empty() {
            return None;
        }
        let mut cached = self.match_cache.borrow_mut();
        if let Some(cache) = cached.as_ref()
            && let Some(matcher) =
                MultiMatcher::try_with_cache(&ctx.exclusions, &self.matcher_roots, &ctx.cwd, cache)
        {
            return Some(matcher);
        }
        let matcher = MultiMatcher::cached(&ctx.exclusions, &self.matcher_roots, &ctx.cwd);
        *cached = matcher.cache();
        Some(matcher)
    }

    fn matching_ancestor(
        &self,
        session: &Session,
        matcher: &MultiMatcher<'_>,
        stores: &mut StoreResolver,
    ) -> Result<crate::Exclusions> {
        let namespace = self.namespace_for(Agent::Antigravity);
        let store = stores.resolve_in(matcher, namespace, Path::new(&session.source));
        let mut cached = self.hidden.borrow_mut();
        if let Some(hidden) = cached.as_ref() {
            return hidden.matching(namespace, store, &session.key.id);
        }
        let rows = links::rows(&self.connection, Some(namespace))?;
        let exclusions = &self.context.exclusions;
        let hidden = hidden_conversations(
            &self.connection,
            namespace,
            exclusions,
            matcher,
            &rows,
            stores,
        )?;
        let matching = hidden.matching(namespace, store, &session.key.id)?;
        *cached = Some(hidden);
        Ok(matching)
    }

    /// The stored session of a source that a refresh would keep under this list as it is.
    pub(super) fn keepable(
        &self,
        raw: &RawSession,
        matcher: Option<&MultiMatcher<'_>>,
    ) -> Result<Option<Session>> {
        if !self.checks_ancestry(raw.key.agent) || !self.readable(raw.key.agent) {
            return Ok(None);
        }
        self.keepable.borrow_mut().insert(raw.source.clone());
        Ok(self.session_with(&raw.key, matcher)?.map(|(s, _)| s))
    }

    /// Covers rows another process added without this session's exclusions.
    fn withholds(
        &self,
        session: &Session,
        row: &Row<'_>,
        matcher: Option<&MultiMatcher<'_>>,
        stores: &mut StoreResolver,
    ) -> Result<bool> {
        let Some(matcher) = matcher else {
            return Ok(false);
        };
        let key = &session.key;
        let dependencies: Vec<PathBuf> = decode(&row.get::<_, String>(1)?)?;
        let mut matching = matcher.matching(key, &dependencies);
        let ancestry = self.checks_ancestry(key.agent);
        if ancestry {
            matching = matching.union(self.matching_ancestor(session, matcher, stores)?);
        }
        if key.agent == Agent::Antigravity
            && let Some(parent) = session.parent.as_ref()
        {
            let store = stores.resolve_in(
                matcher,
                self.namespace_for(Agent::Antigravity),
                Path::new(&session.source),
            );
            matching = matching.union(matcher.matching_in(store, parent));
        }
        let withheld = !matching.is_empty();
        self.matches.borrow_mut().add_entries(&matching);
        self.note_excluded(withheld);
        if withheld || !ancestry {
            return Ok(withheld);
        }
        let judged = row.get::<_, String>(2)? == self.policy
            || self.keepable.borrow().contains(&session.source);
        Ok(!judged
            || self
                .deferred_antigravity
                .as_ref()
                .is_some_and(|seen| !seen.contains(&key.id)))
    }

    fn unreadable(&self, key: &SessionKey, matcher: Option<&MultiMatcher<'_>>) -> Result<bool> {
        if self.context.exclusions.is_empty() {
            return Ok(false);
        }
        let session = match matcher {
            Some(matcher) => self.session_with(key, Some(matcher))?,
            None => self.session_with_policy(key)?,
        };
        Ok(session.is_none())
    }

    pub fn visit_entries(
        &self,
        key: &SessionKey,
        emit: &mut dyn FnMut(Entry) -> Result<()>,
    ) -> Result<()> {
        self.visit_entries_in(key, None, emit)
    }

    pub(crate) fn visit_entries_in(
        &self,
        key: &SessionKey,
        bounds: Option<&RangeInclusive<u64>>,
        emit: &mut dyn FnMut(Entry) -> Result<()>,
    ) -> Result<()> {
        self.visit_entries_with(key, bounds, None, emit)
    }

    pub(super) fn visit_entries_with(
        &self,
        key: &SessionKey,
        bounds: Option<&RangeInclusive<u64>>,
        matcher: Option<&MultiMatcher<'_>>,
        emit: &mut dyn FnMut(Entry) -> Result<()>,
    ) -> Result<()> {
        self.ready(key.agent)?;
        if self.unreadable(key, matcher)? {
            return Ok(());
        }
        let (predicate, sqlite_bounds) = if let Some(bounds) = bounds {
            let Ok(start) = i64::try_from(*bounds.start()) else {
                return Ok(());
            };
            if bounds.is_empty() {
                return Ok(());
            }
            let end = i64::try_from(*bounds.end()).unwrap_or(i64::MAX);
            (" AND x.entry_index BETWEEN ?4 AND ?5", Some((start, end)))
        } else {
            ("", None)
        };
        let sql = format!(
            "SELECT x.entry_index,x.source_id,x.timestamp,x.timestamp_raw,x.role,x.kind,x.subtype,x.tool_name,x.automated,x.text||x.text_tail,x.searchable,x.origin FROM entries x {VISIBLE} AND x.agent=?2 AND x.id=?3{predicate} ORDER BY x.entry_index"
        );
        let mut statement = self.connection.prepare(&sql)?;
        let namespace = self.namespace_for(key.agent);
        let agent = key.agent.to_string();
        let mut rows = if let Some((start, end)) = sqlite_bounds {
            statement.query((namespace, &agent, &key.id, start, end))?
        } else {
            statement.query((namespace, &agent, &key.id))?
        };
        while let Some(row) = rows.next()? {
            emit(read_entry(row, key)?)?;
        }
        Ok(())
    }

    /// Visits the entries before index `before`, or all.
    pub(crate) fn visit_events(
        &self,
        key: &SessionKey,
        before: Option<u64>,
        since: i64,
        until: i64,
        matcher: Option<&MultiMatcher<'_>>,
        emit: &mut dyn FnMut(Event) -> Result<()>,
    ) -> Result<()> {
        self.ready(key.agent)?;
        if self.unreadable(key, matcher)? {
            return Ok(());
        }
        let sql = format!(
            "SELECT x.timestamp,x.role='user' AND x.kind='message' AND NOT x.automated FROM entries x {VISIBLE} AND x.agent=?2 AND x.id=?3 AND (x.timestamp IS NULL OR (x.timestamp>=?4 AND x.timestamp<?5)) AND x.entry_index<?6 ORDER BY x.entry_index"
        );
        let before = before.map_or(i64::MAX, |index| i64::try_from(index).unwrap_or(i64::MAX));
        let mut statement = self.connection.prepare(&sql)?;
        let mut rows = statement.query(params![
            self.namespace_for(key.agent),
            key.agent.to_string(),
            key.id,
            since,
            until,
            before
        ])?;
        while let Some(row) = rows.next()? {
            emit(Event {
                timestamp: row.get(0)?,
                human_prompt: row.get(1)?,
            })?;
        }
        Ok(())
    }

    pub fn visit_documents(
        &self,
        key: &SessionKey,
        candidate_literal: Option<&str>,
        emit: &mut dyn FnMut(Document) -> Result<()>,
    ) -> Result<()> {
        self.ready(key.agent)?;
        if self.unreadable(key, None)? {
            return Ok(());
        }
        self.matching_documents(std::slice::from_ref(key), candidate_literal, emit)
    }

    pub fn visit_search_documents(
        &self,
        candidate_literal: Option<&str>,
        emit: &mut dyn FnMut(Document) -> Result<()>,
    ) -> Result<()> {
        let mut keys = Vec::new();
        self.visit_sessions(&mut |session| {
            keys.push(session.key);
            Ok(())
        })?;
        self.matching_documents(&keys, candidate_literal, emit)
    }

    fn matching_documents(
        &self,
        keys: &[SessionKey],
        candidate_literal: Option<&str>,
        emit: &mut dyn FnMut(Document) -> Result<()>,
    ) -> Result<()> {
        self.pin()?;
        let kinds = BTreeSet::new();
        let prefilter = self.prefilter(candidate_literal, keys, &kinds)?;
        let entry_filter = EntryFilter::default();
        keys.iter().try_for_each(|key| {
            prefilter.documents(key).map_or(Ok(()), |documents| {
                self.session_documents(key, documents, &kinds, &entry_filter, emit)
            })
        })
    }

    pub(crate) fn small_search_session(&self, key: &SessionKey) -> Result<bool> {
        let mut statement = self.connection.prepare_cached(&SESSION_SIZE_SQL)?;
        Ok(statement.query_row(
            params![
                self.namespace_for(key.agent),
                key.agent.as_str(),
                key.id,
                DIRECT_SCAN_DOCUMENTS,
                DIRECT_SCAN_BYTES
            ],
            |r| r.get(0),
        )?)
    }

    fn prefilter(
        &self,
        candidate_literal: Option<&str>,
        keys: &[SessionKey],
        kinds: &BTreeSet<Kind>,
    ) -> Result<Prefilter> {
        self.with_prefilter(
            &CandidateTerms {
                positive: candidate_literal.as_slice(),
                ..CandidateTerms::default()
            },
            keys,
            kinds,
            false,
            |_, collect| collect(),
        )
    }

    fn fts_query_params(&self, keys: &[&SessionKey]) -> Result<(bool, String, String)> {
        let first = keys
            .first()
            .map(|key| self.namespace_for(key.agent))
            .unwrap_or_default();
        let single = keys
            .iter()
            .all(|key| self.namespace_for(key.agent) == first);
        let ns_param = if single {
            first.to_owned()
        } else {
            let map: BTreeMap<&str, &str> = keys
                .iter()
                .map(|key| (key.agent.as_str(), self.namespace_for(key.agent)))
                .collect();
            encode(&map)?
        };
        Ok((single, ns_param, encode(&keys)?))
    }

    fn fts_statement(&self, single: bool, probe: bool) -> Result<rusqlite::CachedStatement<'_>> {
        Ok(self.connection.prepare_cached(match (single, probe) {
            (true, true) => &RECENT_FTS_CANDIDATE_SQL,
            (true, false) => &FTS_CANDIDATE_SQL,
            (false, true) => &MULTI_RECENT_FTS_CANDIDATE_SQL,
            (false, false) => &MULTI_FTS_CANDIDATE_SQL,
        })?)
    }

    fn collect_nul_candidates(
        &self,
        single: bool,
        ns_param: &str,
        encoded_keys: &str,
        kinds: &str,
        found: &mut BTreeMap<SessionKey, Vec<i64>>,
    ) -> Result<()> {
        let has_nul: bool = self
            .connection
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM search_documents INDEXED BY documents_nul WHERE has_nul=1)",
            )?
            .query_row([], |row| row.get(0))?;
        if !has_nul {
            return Ok(());
        }
        let mut statement = self.connection.prepare_cached(if single {
            &NUL_CANDIDATE_SQL
        } else {
            &MULTI_NUL_CANDIDATE_SQL
        })?;
        let mut rows = statement.query(params![ns_param, encoded_keys, kinds])?;
        while let Some(row) = rows.next()? {
            collect_candidate(row, found)?;
        }
        Ok(())
    }

    pub(crate) fn with_prefilter<T>(
        &self,
        terms: &CandidateTerms<'_>,
        keys: &[SessionKey],
        kinds: &BTreeSet<Kind>,
        probe_recent: bool,
        run: impl FnOnce(bool, &mut dyn FnMut() -> Result<Prefilter>) -> Result<T>,
    ) -> Result<T> {
        let Some(phrase) = candidate_expression(terms.positive) else {
            return run(false, &mut || Ok(Prefilter::All));
        };
        if keys.is_empty() {
            return run(false, &mut || Ok(Prefilter::Candidates(BTreeMap::new())));
        }
        let kinds = encode(&kinds)?;
        let borrowed: Vec<&SessionKey> = keys.iter().collect();
        let (single, ns_param, encoded_keys) = self.fts_query_params(&borrowed)?;
        let mut statement = self.fts_statement(single, probe_recent)?;
        let mut rows = statement.query(params![&ns_param, &encoded_keys, &kinds, phrase])?;
        let mut found = BTreeMap::new();
        let mut common = false;
        if probe_recent {
            for offset in 0..=COMMON_FTS_MATCHES {
                let Some(row) = rows.next()? else {
                    break;
                };
                collect_candidate(row, &mut found)?;
                common = offset == COMMON_FTS_MATCHES;
            }
        }
        run(common, &mut || {
            while let Some(row) = rows.next()? {
                collect_candidate(row, &mut found)?;
            }
            self.collect_nul_candidates(single, &ns_param, &encoded_keys, &kinds, &mut found)?;
            self.include_negative_candidates(std::mem::take(&mut found), terms, &kinds)
        })
    }

    fn include_negative_candidates(
        &self,
        mut found: BTreeMap<SessionKey, Vec<i64>>,
        terms: &CandidateTerms<'_>,
        kinds: &str,
    ) -> Result<Prefilter> {
        if terms.negative.is_empty() {
            return Ok(Prefilter::Candidates(found));
        }
        for key in terms.live {
            found.entry(key.clone()).or_default();
        }
        if found.is_empty() {
            return Ok(Prefilter::Candidates(found));
        }
        let Some(phrase) = candidate_expression(terms.negative) else {
            return Ok(Prefilter::ScanCandidates(found.into_keys().collect()));
        };
        let probe = found.len() <= DIRECT_NEGATIVE_SESSIONS;
        let borrowed: Vec<&SessionKey> = found.keys().collect();
        let (single, ns_param, encoded_keys) = self.fts_query_params(&borrowed)?;
        let mut statement = self.fts_statement(single, probe)?;
        let mut rows = statement.query(params![ns_param, encoded_keys, kinds, phrase])?;
        let mut seen = 0;
        while let Some(row) = rows.next()? {
            seen += 1;
            if probe && seen == COMMON_FTS_MATCHES + 1 && self.small_negative_scope(&found)? {
                return Ok(Prefilter::ScanCandidates(found.into_keys().collect()));
            }
            collect_candidate(row, &mut found)?;
        }
        for ids in found.values_mut() {
            ids.sort_unstable();
            ids.dedup();
        }
        Ok(Prefilter::Candidates(found))
    }

    fn small_negative_scope(&self, found: &BTreeMap<SessionKey, Vec<i64>>) -> Result<bool> {
        for key in found.keys() {
            if !self.small_search_session(key)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn session_documents(
        &self,
        key: &SessionKey,
        documents: Documents<'_>,
        kinds: &BTreeSet<Kind>,
        entry_filter: &EntryFilter,
        emit: &mut dyn FnMut(Document) -> Result<()>,
    ) -> Result<()> {
        self.session_documents_until(key, documents, kinds, entry_filter, &mut |doc| {
            emit(doc)?;
            Ok(ControlFlow::Continue(()))
        })
    }

    pub(crate) fn session_documents_until(
        &self,
        key: &SessionKey,
        documents: Documents<'_>,
        kinds: &BTreeSet<Kind>,
        entry_filter: &EntryFilter,
        emit: &mut dyn FnMut(Document) -> Result<ControlFlow<()>>,
    ) -> Result<()> {
        self.ready(key.agent)?;
        let agent = key.agent.to_string();
        let kinds = encode(&kinds)?;
        let mut statement = self.connection.prepare_cached(match documents {
            Documents::All => &SESSION_SCAN_SQL,
            Documents::Only(_) => &SESSION_IDS_SQL,
        })?;
        let namespace = self.namespace_for(key.agent);
        let mut rows = match documents {
            Documents::All => statement.query(params![namespace, agent, key.id, kinds])?,
            Documents::Only(ids) => {
                statement.query(params![namespace, agent, key.id, kinds, encode(&ids)?])?
            }
        };
        let entry_filter_active = entry_filter.is_active();
        while let Some(row) = rows.next()? {
            let entry_index: Option<u64> = row.get(0)?;
            if entry_index.is_none() && entry_filter_active {
                continue;
            }
            let kind = row_text(row, 1, row.get_ref(1)?)?;
            let role = match row.get_ref(4)? {
                ValueRef::Null => None,
                value => Some(row_text(row, 4, value)?),
            };
            let timestamp = row.get(6)?;
            let mut text: String = if entry_index.is_some() {
                if entry_filter_active
                    && !entry_filter.accepts(role.unwrap_or(""), kind, row.get(7)?, timestamp)
                {
                    continue;
                }
                row.get(2)?
            } else {
                decode::<Session>(&row.get::<_, String>(3)?)?
                    .title
                    .unwrap_or_default()
            };
            let start: usize = row.get(5)?;
            if !text.is_char_boundary(start) {
                return Err(Error::InvalidArgument(
                    "search document offset is not a character boundary".into(),
                ));
            }
            text.drain(..start);
            if emit(Document {
                role: role.map(str::to_owned),
                session: key.clone(),
                entry_index,
                kind: kind.to_owned(),
                text,
                timestamp,
            })?
            .is_break()
            {
                break;
            }
        }
        Ok(())
    }
}

pub(super) fn verify_integrity(connection: &Connection) -> Result<()> {
    let failed = || Error::InvalidArgument("index integrity check failed".into());
    let integrity: String = connection.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
    if integrity != "ok" || connection.prepare("PRAGMA foreign_key_check")?.exists([])? {
        return Err(failed());
    }
    connection.execute(
        "INSERT INTO search_fts(search_fts,rank) VALUES('integrity-check',1)",
        [],
    )?;
    let counts: (i64, i64) = connection.query_row(
        "SELECT (SELECT count(*) FROM search_documents),(SELECT count(*) FROM search_fts)",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if counts.0 != counts.1 {
        return Err(failed());
    }
    let mut sample = connection.prepare(&format!("WITH picked AS (SELECT document_id FROM (SELECT document_id,row_number() OVER (ORDER BY document_id)-1 AS n FROM search_documents) WHERE n%?1=0 LIMIT ?2) SELECT x.document_id,x.text_start,x.has_nul,CASE WHEN x.entry_index IS NULL THEN t.metadata ELSE e.text||e.text_tail END,x.entry_index IS NULL,x.entry_index IS NULL OR e.tail_start=length(CAST(e.text AS BLOB)) FROM picked p JOIN search_documents x ON x.document_id=p.document_id {SESSION_JOIN} {ENTRY_JOIN} ORDER BY x.document_id"))?;
    let mut matched = connection
        .prepare("SELECT count(*) FROM search_fts WHERE search_fts MATCH ?1 AND rowid=?2")?;
    let mut rows = sample.query(params![sample_stride(counts.0), INTEGRITY_SAMPLE])?;
    while let Some(row) = rows.next()? {
        let document: i64 = row.get(0)?;
        let start: usize = row.get(1)?;
        let stored: String = row.get(3)?;
        let text = if row.get(4)? {
            decode::<Session>(&stored)?.title.unwrap_or_default()
        } else {
            stored
        };
        let slice = text.get(start..).ok_or_else(failed)?;
        if !row.get::<_, bool>(5)? || row.get::<_, bool>(2)? != slice.contains('\0') {
            return Err(failed());
        }
        let trigram: String = fts_text(slice).chars().take(3).collect();
        if trigram.chars().count() < 3 || trigram.contains('\0') {
            continue;
        }
        let phrase = format!("\"{}\"", trigram.replace('"', "\"\""));
        let found: i64 = matched.query_row(params![phrase, document], |r| r.get(0))?;
        if found != 1 {
            return Err(failed());
        }
    }
    Ok(())
}

const INTEGRITY_SAMPLE: i64 = 100;

fn sample_stride(documents: i64) -> i64 {
    ((documents + INTEGRITY_SAMPLE - 1) / INTEGRITY_SAMPLE).max(1)
}

fn row_text<'a>(row: &Row<'_>, column: usize, value: ValueRef<'a>) -> rusqlite::Result<&'a str> {
    if let ValueRef::Text(bytes) = value {
        return str::from_utf8(bytes).map_err(|error| rusqlite::Error::Utf8Error(column, error));
    }
    Err(rusqlite::Error::InvalidColumnType(
        column,
        row.as_ref().column_name(column)?.into(),
        value.data_type(),
    ))
}

fn read_entry(row: &Row<'_>, key: &SessionKey) -> Result<Entry> {
    let kind = parse_kind(&row.get::<_, String>(5)?)?;
    Ok(Entry {
        session: key.clone(),
        index: row.get(0)?,
        source_id: row.get(1)?,
        timestamp: row.get(2)?,
        timestamp_raw: row.get(3)?,
        role: row.get(4)?,
        kind,
        subtype: row.get(6)?,
        tool_name: row.get(7)?,
        automated: row.get(8)?,
        origin: row.get::<_, String>(11)?.parse()?,
        text: row.get(9)?,
        searchable: parse_searchable(&row.get::<_, String>(10)?)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn fixture(count: usize) -> (tempfile::TempDir, IndexSession, Vec<SessionKey>) {
        text_fixture(count, &["chosen".into(), "other".into()], "ordinary text")
    }

    fn text_fixture(
        count: usize,
        ids: &[String],
        text: &str,
    ) -> (tempfile::TempDir, IndexSession, Vec<SessionKey>) {
        let dir = tempfile::tempdir().unwrap();
        let ctx = crate::testing::context(dir.path());
        fs::create_dir_all(&ctx.roots.claude_projects).unwrap();
        for id in ids {
            let records = (0..count)
                .map(|i| {
                    serde_json::json!({"type":"assistant", "sessionId":id,
                "timestamp":"2026-11-16T00:00:00Z", "message":if i == 0 {"needle"} else {text}})
                    .to_string()
                })
                .collect::<Vec<_>>()
                .join("\n");
            fs::write(
                ctx.roots.claude_projects.join(format!("{id}.jsonl")),
                records,
            )
            .unwrap();
        }
        let mut index = IndexSession::open(&ctx).unwrap();
        index
            .refresh(
                &BTreeSet::from([Agent::Claude]),
                &crate::RefreshOptions::FULL,
            )
            .unwrap();
        let keys = ids
            .iter()
            .map(|id| SessionKey {
                agent: Agent::Claude,
                id: id.into(),
            })
            .collect();
        (dir, index, keys)
    }

    #[test]
    fn append_checkpoints_outlast_a_change_to_another_known_list() {
        let (_dir, index, _) = fixture(1);
        let held = crate::Exclusions::new(["claude:held".parse().unwrap()].into(), []).unwrap();
        let policy = super::super::policy_hash(&held).unwrap();
        let writer = stored_under(&index, &policy);
        writer.execute("UPDATE sources SET recheck=1", []).unwrap();
        let found = || rechecked(&index.connection, &index, Agent::Claude).unwrap();

        assert!(found().is_empty());
        record_policy(&writer, &held).unwrap();
        assert_eq!(found().len(), 2);
    }

    fn stored_under(index: &IndexSession, policy: &str) -> Connection {
        let writer =
            Connection::open(index.context.index_dir.join(super::super::DATABASE)).unwrap();
        writer
            .execute("UPDATE sources SET policy=?1", [policy])
            .unwrap();
        writer
    }

    #[test]
    fn a_row_is_served_unseen_only_if_the_active_list_has_every_earlier_entry() {
        let list = |ids: &[&str]| {
            let ids = ids.iter().map(|id| id.parse().unwrap()).collect();
            crate::Exclusions::new(ids, []).unwrap()
        };
        let (one, both) = (
            list(&["claude:held-1"]),
            list(&["claude:held-1", "claude:held-2"]),
        );
        for (name, earlier, current, recorded, served) in [
            ("first", list(&[]), &one, true, true),
            ("grown", one.clone(), &both, true, true),
            ("reduced", both.clone(), &one, true, false),
            ("cleared", one.clone(), &list(&[]), true, false),
            ("unknown", one.clone(), &both, false, false),
        ] {
            let (_dir, index, keys) = fixture(1);
            let writer = stored_under(&index, &super::super::policy_hash(&earlier).unwrap());
            if recorded {
                record_policy(&writer, &earlier).unwrap();
            }
            drop(writer);
            let ctx = index.context.clone().with_exclusions(current.clone());
            drop(index);
            let index = IndexSession::open(&ctx).unwrap();
            let file = format!("{}.jsonl", keys[0].id);
            let source = ctx.roots.claude_projects.join(file);
            let cached = cache(&index.connection, &index, Agent::Claude).unwrap();

            assert_eq!(
                cached.serves_unseen(source.to_str().unwrap(), true),
                served,
                "{name}"
            );
        }
    }

    #[test]
    fn an_outdated_row_of_another_list_needs_a_complete_inventory() {
        let dir = tempfile::tempdir().unwrap();
        let (listing, _) = crate::testing::antigravity_store(dir.path());
        let earlier = listing
            .clone()
            .with_exclusions(crate::Exclusions::default());
        drop(crate::testing::index_with_older_reader(&earlier));
        let index = IndexSession::open(&listing).unwrap();
        let reader = crate::sources::source_for(&listing.discovery(), Agent::Antigravity).unwrap();
        let found = reader.discover_with(&listing.discovery(), None).unwrap();

        let cached = cache(&index.connection, &index, Agent::Antigravity).unwrap();

        assert!(cached.is_outdated(&found.sessions[0], true));
        assert!(!cached.is_outdated(&found.sessions[0], false));
    }

    #[test]
    fn a_row_with_a_diagnostic_about_a_listed_file_is_not_reused() {
        let (dir, index, _) = fixture(1);
        let titles = dir.path().join("titles.jsonl");
        let list = crate::Exclusions::new(BTreeSet::new(), [titles.clone()]).unwrap();
        let ctx = index.context.clone().with_exclusions(list);
        drop(index);
        let index = IndexSession::open(&ctx).unwrap();
        let about = crate::Diagnostic {
            source: Some(titles.to_str().unwrap().into()),
            ..super::super::refresh::diagnostic(Agent::Claude, None, "malformed_records", "")
        };
        stored_under(&index, empty_policy())
            .execute(
                "UPDATE sources SET diagnostics=?1 WHERE id='chosen'",
                [encode(&[about]).unwrap()],
            )
            .unwrap();

        let cached = cache(&index.connection, &index, Agent::Claude).unwrap();

        let ids: Vec<_> = cached
            .discovery
            .by_source
            .values()
            .map(|source| source.key.id.as_str())
            .collect();
        assert_eq!(ids, ["other"]);
    }

    #[test]
    fn an_antigravity_row_is_reused_only_if_no_list_changed_it() {
        use ListChange::{Cleared, First, Grown, Reduced};
        let database = "/store/conversations/child.db";
        let native = AntigravityRow {
            source: database,
            dependencies: &[database.into(), "/store/history.jsonl".into()],
            parent: None,
            textless: false,
        };
        let child = AntigravityRow {
            parent: Some("top"),
            ..native
        };
        let legacy = AntigravityRow {
            source: "/store/conversations/child.pb",
            ..native
        };
        let textless = AntigravityRow {
            textless: true,
            ..child
        };
        let archived = AntigravityRow {
            source: "/archive/child.jsonl",
            dependencies: &["/archive/child.jsonl".into()],
            ..native
        };
        let archived_child = AntigravityRow {
            parent: Some("top"),
            ..archived
        };
        for (name, row, masked, reused) in [
            (
                "no stored parent, unmasked",
                native,
                false,
                &[First, Grown, Reduced, Cleared][..],
            ),
            ("no stored parent, masked", native, true, &[]),
            (
                "a stored parent",
                child,
                true,
                &[First, Grown, Reduced, Cleared],
            ),
            (
                "no database, unmasked",
                legacy,
                false,
                &[First, Grown, Reduced, Cleared],
            ),
            ("no database, masked", legacy, true, &[]),
            ("textless", textless, false, &[First]),
            ("archived", archived, false, &[First, Grown, Cleared]),
            (
                "archived child",
                archived_child,
                false,
                &[First, Grown, Reduced],
            ),
        ] {
            let changes: Vec<_> = [First, Grown, Reduced, Cleared]
                .into_iter()
                .filter(|change| row.independent_of(*change, masked))
                .collect();
            assert_eq!(changes, reused, "{name}");
        }
    }

    fn plan(index: &IndexSession, sql: &str, bindings: impl rusqlite::Params) -> Vec<String> {
        index
            .connection
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .unwrap()
            .query_map(bindings, |row| row.get(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    fn candidates(index: &IndexSession, literal: &str, keys: &[SessionKey]) -> Prefilter {
        index
            .prefilter(Some(literal), keys, &BTreeSet::new())
            .unwrap()
    }

    #[test]
    fn bundled_candidate_plan_uses_rowids_and_the_nul_fallback() {
        let (_dir, index, keys_raw) = fixture(128);
        let keys = encode(&keys_raw).unwrap();
        let namespace = index.namespace_for(Agent::Claude);
        for sql in [&*FTS_CANDIDATE_SQL, &*RECENT_FTS_CANDIDATE_SQL] {
            let steps = plan(&index, sql, params![namespace, keys, "[]", "\"missing\""]);
            for expected in [
                "SCAN search_fts VIRTUAL TABLE",
                "SEARCH x USING INTEGER PRIMARY KEY",
            ] {
                assert!(
                    steps.iter().any(|line| line.contains(expected)),
                    "{steps:?}"
                );
            }
        }
        let agent_map = encode(&BTreeMap::from([(
            Agent::Claude.as_str(),
            index.namespace_for(Agent::Claude),
        )]))
        .unwrap();
        for sql in [&*MULTI_FTS_CANDIDATE_SQL, &*MULTI_RECENT_FTS_CANDIDATE_SQL] {
            let steps = plan(&index, sql, params![agent_map, keys, "[]", "\"missing\""]);
            for expected in [
                "SCAN search_fts VIRTUAL TABLE",
                "SEARCH x USING INTEGER PRIMARY KEY",
            ] {
                assert!(
                    steps.iter().any(|line| line.contains(expected)),
                    "{steps:?}"
                );
            }
        }
        for (sql, ns) in [
            (&*NUL_CANDIDATE_SQL, namespace),
            (&*MULTI_NUL_CANDIDATE_SQL, agent_map.as_str()),
        ] {
            let steps = plan(&index, sql, params![ns, keys, "[]"]);
            assert!(
                steps.iter().any(|line| line.contains("documents_nul")),
                "{steps:?}"
            );
        }
    }

    #[test]
    fn prefilter_lists_candidate_documents_of_the_given_sessions_only() {
        let (_dir, index, keys) = fixture(128);
        let Prefilter::Candidates(found) = candidates(&index, "NEEDLE", &keys) else {
            panic!("an ASCII literal must produce candidates");
        };
        assert_eq!(
            found.keys().collect::<Vec<_>>(),
            keys.iter().collect::<Vec<_>>()
        );
        assert!(found.values().all(|ids| ids.len() == 1), "{found:?}");
        let Prefilter::Candidates(chosen) = candidates(&index, "NEEDLE", &keys[..1]) else {
            panic!("an ASCII literal must produce candidates");
        };
        assert_eq!(chosen.keys().collect::<Vec<_>>(), [&keys[0]]);
        assert!(matches!(candidates(&index, "ne", &keys), Prefilter::All));
    }

    #[test]
    fn a_rare_negative_does_not_expand_a_small_candidate_session() {
        let (_dir, index, keys) = fixture(10);
        let prefilter = index
            .with_prefilter(
                &CandidateTerms {
                    positive: &["needle"],
                    negative: &["missing"],
                    ..CandidateTerms::default()
                },
                &keys[..1],
                &BTreeSet::new(),
                false,
                |_, build| build(),
            )
            .unwrap();
        assert!(
            matches!(prefilter.documents(&keys[0]), Some(Documents::Only(ids)) if ids.len() == 1)
        );
    }

    fn session_fixture() -> (tempfile::TempDir, IndexSession, Vec<SessionKey>, String) {
        let ids: Vec<_> = (0..3).map(|i| format!("session-{i}")).collect();
        let payload = "x".repeat(8190);
        let (dir, index, keys) = text_fixture(10, &ids, &payload);
        (dir, index, keys, payload)
    }

    #[test]
    fn session_scan_plan_follows_the_session_index_without_sorting() {
        let (_dir, index, _keys, _payload) = session_fixture();
        let scan = plan(
            &index,
            &SESSION_SCAN_SQL,
            params![
                index.namespace_for(Agent::Claude),
                "claude",
                "session-1",
                "[]"
            ],
        );
        assert!(
            scan.iter().any(|line| line.contains("documents_session")),
            "{scan:?}"
        );
        assert!(
            scan.iter().all(|line| !line.contains("TEMP B-TREE")),
            "{scan:?}"
        );
    }

    #[test]
    fn session_ids_plan_seeks_documents_by_rowid() {
        let (_dir, index, _keys, _payload) = session_fixture();
        let seek = plan(
            &index,
            &SESSION_IDS_SQL,
            params![
                index.namespace_for(Agent::Claude),
                "claude",
                "session-1",
                "[]",
                "[1,2]"
            ],
        );
        assert!(
            seek.iter()
                .any(|line| line.contains("SEARCH x USING INTEGER PRIMARY KEY")),
            "{seek:?}"
        );
    }

    #[test]
    fn session_documents_come_in_entry_order() {
        let (_dir, index, keys, payload) = session_fixture();
        let mut observed = Vec::new();
        index
            .session_documents(
                &keys[1],
                Documents::All,
                &BTreeSet::new(),
                &EntryFilter::default(),
                &mut |doc| {
                    let expected = if doc.entry_index == Some(0) {
                        "needle"
                    } else {
                        payload.as_str()
                    };
                    assert_eq!(doc.text, expected);
                    observed.push((doc.session.id, doc.entry_index));
                    Ok(())
                },
            )
            .unwrap();
        let expected: Vec<_> = (0..10)
            .map(|entry| ("session-1".into(), Some(entry)))
            .collect();
        assert_eq!(observed, expected);
    }

    #[test]
    fn bounded_entry_visits_skip_unrelated_payloads_and_clip_sqlite_ordinals() {
        let (_dir, index, keys) = fixture(3);
        let writer =
            Connection::open(index.context.index_dir.join(super::super::DATABASE)).unwrap();
        writer
            .execute_batch(
                "BEGIN;
                 UPDATE entries SET text=x'ff' WHERE id='chosen' AND entry_index=0;
                 UPDATE entries SET entry_index=9223372036854775807 WHERE id='chosen' AND entry_index=2;
                 UPDATE search_documents SET entry_index=9223372036854775807 WHERE id='chosen' AND entry_index=2;
                 COMMIT;",
            )
            .unwrap();
        let max = u64::try_from(i64::MAX).unwrap();
        let visit = |bounds| {
            let mut observed = Vec::new();
            index
                .visit_entries_in(&keys[0], Some(&bounds), &mut |entry| {
                    assert_eq!(entry.text, "ordinary text");
                    observed.push(entry.index);
                    Ok(())
                })
                .unwrap();
            observed
        };
        assert_eq!(visit(1..=1), [1]);
        assert_eq!(visit(1..=u64::MAX), [1, max]);
        assert_eq!(visit(max..=max), [max]);
        assert_eq!(visit(max + 1..=u64::MAX), Vec::<u64>::new());
        assert!(index.visit_entries(&keys[0], &mut |_| Ok(())).is_err());
    }

    #[test]
    fn fts_text_folds_the_non_ascii_case_variants_of_ascii_letters() {
        assert_eq!(fts_text("MiXeD"), "mixed");
        assert_eq!(
            fts_text("\u{212A}elvin \u{017F}tate École"),
            "kelvin state École"
        );
        let letter = regex::Regex::new("(?i)^[a-z]$").unwrap();
        let variants: Vec<char> = (0x80..=0x0010_FFFF_u32)
            .filter_map(char::from_u32)
            .filter(|ch| letter.is_match(ch.encode_utf8(&mut [0; 4])))
            .collect();
        assert_eq!(variants, ['\u{017F}', '\u{212A}']);
        assert!(
            variants
                .iter()
                .all(|ch| fts_text(&ch.to_string()).is_ascii())
        );
    }

    #[test]
    fn date_filtered_documents_still_validate_kind_and_role() {
        let (_dir, index, keys) = fixture(1);
        let Prefilter::Candidates(ids) = candidates(&index, "needle", &keys) else {
            panic!("expected indexed candidates");
        };
        let writer =
            Connection::open(index.context.index_dir.join(super::super::DATABASE)).unwrap();
        let filter = EntryFilter {
            until: Some(0),
            ..EntryFilter::default()
        };
        for (table, name, column, valid) in [
            ("search_documents", "kind", 1, "'message'"),
            ("entries", "role", 4, "'assistant'"),
        ] {
            let set = |value| {
                writer
                    .execute(
                        &format!("UPDATE {table} SET {name}={value} WHERE id='chosen'"),
                        [],
                    )
                    .unwrap();
            };
            for (value, utf8) in [("CAST(x'ff' AS TEXT)", true), ("x'ff'", false)] {
                set(value);
                for docs in [Documents::All, Documents::Only(&ids[&keys[0]])] {
                    let err = index
                        .session_documents(&keys[0], docs, &BTreeSet::new(), &filter, &mut |_| {
                            panic!("a malformed row cannot be emitted")
                        })
                        .unwrap_err();
                    match (utf8, err) {
                        (true, Error::Sqlite(rusqlite::Error::Utf8Error(i, _)))
                        | (false, Error::Sqlite(rusqlite::Error::InvalidColumnType(i, _, _))) => {
                            assert_eq!(i, column);
                        }
                        (_, err) => panic!("unexpected error: {err:?}"),
                    }
                }
            }
            set(valid);
        }
    }

    #[test]
    fn filtered_documents_and_timeline_do_not_hydrate_rejected_text() {
        let (_dir, index, keys) =
            text_fixture(2, &["chosen".into(), "other".into()], "another needle");
        let writer =
            Connection::open(index.context.index_dir.join(super::super::DATABASE)).unwrap();
        writer
            .execute(
                "UPDATE entries SET text=x'ff',role='user' WHERE id='other' OR entry_index=1",
                [],
            )
            .unwrap();
        writer
            .execute(
                "UPDATE search_documents SET kind='tool' WHERE id='chosen' AND entry_index=1",
                [],
            )
            .unwrap();
        let kinds = BTreeSet::from([Kind::Message]);
        let prefilter = index.prefilter(Some("needle"), &keys, &kinds).unwrap();
        let candidate = prefilter.documents(&keys[0]).unwrap();
        assert!(matches!(candidate, Documents::Only(ids) if ids.len() == 1));
        let no_kinds = BTreeSet::new();
        let prefilter = index.prefilter(Some("needle"), &keys, &no_kinds).unwrap();
        let unfiltered_candidate = prefilter.documents(&keys[0]).unwrap();
        assert!(matches!(unfiltered_candidate, Documents::Only(ids) if ids.len() == 2));
        let inactive = EntryFilter::default();
        let assistant = EntryFilter {
            roles: BTreeSet::from(["assistant".into()]),
            ..EntryFilter::default()
        };
        for (documents, kinds, filter) in [
            (Documents::All, &kinds, &inactive),
            (candidate, &kinds, &inactive),
            (Documents::All, &no_kinds, &assistant),
            (unfiltered_candidate, &no_kinds, &assistant),
        ] {
            let mut found = Vec::new();
            index
                .session_documents(&keys[0], documents, kinds, filter, &mut |doc| {
                    found.push(doc.text);
                    Ok(())
                })
                .unwrap();
            assert_eq!(found, ["needle"]);
        }
        let mut events = Vec::new();
        index
            .visit_events(&keys[1], None, 0, i64::MAX, None, &mut |event| {
                events.push(event.timestamp);
                Ok(())
            })
            .unwrap();
        assert_eq!(events, [Some(1_794_787_200_000), Some(1_794_787_200_000)]);
    }

    #[test]
    fn reused_matches_takes_shared_policy_once() {
        let matched = crate::Exclusions::new(
            [SessionKey {
                agent: Agent::Antigravity,
                id: "top-0003".into(),
            }]
            .into(),
            [],
        )
        .unwrap();
        let mut reused = ReusedMatches::default();
        reused.insert("first".into(), "p1".into(), || matched.clone());
        reused.insert("second".into(), "p1".into(), || matched.clone());

        assert_eq!(reused.take_for("missing"), None);
        assert_eq!(reused.take_for("second"), Some(matched));
        assert_eq!(reused.take_for("first"), None);
    }

    #[test]
    fn policy_matches_falls_back_to_full_list_when_invalid() {
        let (_dir, index, _) = fixture(0);
        let conn = Connection::open(index.context.index_dir.join(super::super::DATABASE)).unwrap();
        let list = crate::Exclusions::new(
            [
                SessionKey {
                    agent: Agent::Antigravity,
                    id: "top-0003".into(),
                },
                SessionKey {
                    agent: Agent::Antigravity,
                    id: "absent-0008".into(),
                },
            ]
            .into(),
            [],
        )
        .unwrap();
        let subset = crate::Exclusions::new(
            [SessionKey {
                agent: Agent::Antigravity,
                id: "top-0003".into(),
            }]
            .into(),
            [],
        )
        .unwrap();
        let outside = crate::Exclusions::new(
            [SessionKey {
                agent: Agent::Antigravity,
                id: "other-0009".into(),
            }]
            .into(),
            [],
        )
        .unwrap();
        let policy = super::super::policy_hash(&list).unwrap();
        let count = || -> i64 {
            conn.query_row("SELECT count(*) FROM policy_matches", [], |r| r.get(0))
                .unwrap()
        };

        record_policy(&conn, &list).unwrap();
        record_policy_matches(&conn, "ns", &policy, &list, &outside).unwrap();
        assert_eq!(count(), 0);

        record_policy_matches(&conn, "ns", &policy, &list, &subset).unwrap();
        assert_eq!(policy_matched(&conn, "ns", &policy, &list).unwrap(), subset);

        conn.execute(
            "UPDATE policy_matches SET matched=?1 WHERE namespace='ns' AND policy=?2",
            params![encode(&outside).unwrap(), policy],
        )
        .unwrap();
        assert_eq!(policy_matched(&conn, "ns", &policy, &list).unwrap(), list);

        conn.execute(
            "UPDATE policy_matches SET matched='{' WHERE namespace='ns' AND policy=?1",
            [&policy],
        )
        .unwrap();
        assert_eq!(policy_matched(&conn, "ns", &policy, &list).unwrap(), list);

        conn.execute("DROP TABLE policy_matches", []).unwrap();
        assert_eq!(policy_matched(&conn, "ns", &policy, &list).unwrap(), list);
    }

    #[test]
    fn policy_matches_triggers_clear_stale_rows() {
        let (_dir, index, _) = fixture(0);
        let conn = Connection::open(index.context.index_dir.join(super::super::DATABASE)).unwrap();
        let list = crate::Exclusions::new(
            [SessionKey {
                agent: Agent::Antigravity,
                id: "top-0003".into(),
            }]
            .into(),
            [],
        )
        .unwrap();
        let policy = super::super::policy_hash(&list).unwrap();
        let count = || -> i64 {
            conn.query_row("SELECT count(*) FROM policy_matches", [], |r| r.get(0))
                .unwrap()
        };

        record_policy(&conn, &list).unwrap();
        conn.execute_batch(
            "INSERT INTO meta(namespace,version,roots) VALUES('ns',10,'{}');
             INSERT INTO refresh_runs(namespace,agent,generation,status,diagnostics)
             VALUES('ns','claude',1,'complete','[]'),('ns','antigravity',1,'complete','[]');",
        )
        .unwrap();

        record_policy_matches(&conn, "ns", &policy, &list, &list).unwrap();
        conn.execute(
            "INSERT INTO sources(namespace,agent,id,source,dependencies,fingerprint,status,generation,state,diagnostics,policy)
             VALUES('ns','claude','c1','/c1','[]','fp','fresh',1,NULL,'[]',?1)",
            [&policy],
        )
        .unwrap();
        assert_eq!(count(), 1);
        conn.execute(
            "UPDATE sources SET generation=2 WHERE namespace='ns' AND agent='claude' AND id='c1'",
            [],
        )
        .unwrap();
        assert_eq!(count(), 1);

        conn.execute(
            "INSERT INTO sources(namespace,agent,id,source,dependencies,fingerprint,status,generation,state,diagnostics,policy)
             VALUES('ns','antigravity','a1','/a1','[]','fp','fresh',1,NULL,'[]',?1)",
            [&policy],
        )
        .unwrap();
        assert_eq!(count(), 0);

        record_policy_matches(&conn, "ns", &policy, &list, &list).unwrap();
        conn.execute(
            "UPDATE sources SET generation=2 WHERE namespace='ns' AND agent='antigravity' AND id='a1'",
            [],
        )
        .unwrap();
        assert_eq!(count(), 0);

        record_policy_matches(&conn, "ns", &policy, &list, &list).unwrap();
        conn.execute("DELETE FROM policies WHERE policy=?1", [&policy])
            .unwrap();
        assert_eq!(count(), 0);
    }
}
