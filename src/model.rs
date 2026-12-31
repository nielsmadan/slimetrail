use serde::{Deserialize, Serialize};
pub use slugline::{
    Agent, Diagnostic, Entry, EntryOrigin, Kind, Roots, Searchable, Session, SessionKey, Timestamp,
    TitleOrigin,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    time::Duration,
};

#[derive(Debug, Copy, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Coverage {
    #[default]
    Compact,
    Full,
}
#[derive(Debug, Copy, Clone, Default, PartialEq, Eq)]
pub enum Admission {
    #[default]
    PerAgent,
    AllOrNothing,
}
#[derive(Debug, Copy, Clone, Default, PartialEq, Eq)]
pub enum BuildPolicy {
    #[default]
    Inline,
    Limit {
        max_ms: u64,
        admission: Admission,
    },
}
#[derive(Debug, Copy, Clone, Default, PartialEq, Eq)]
pub enum RefreshMode {
    #[default]
    Query,
    Full,
}
#[derive(Debug, Copy, Clone, Default, PartialEq, Eq)]
pub struct Progress {
    pub sessions: u64,
    pub total_sessions: u64,
    pub bytes: u64,
    pub total_bytes: u64,
}
#[derive(Debug, Copy, Clone, Default, PartialEq, Eq)]
pub struct Rebuild {
    pub entries: u64,
    pub total_entries: u64,
}
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum RefreshEvent {
    Waiting,
    Clearing,
    Rebuilding(Rebuild),
    Started(Progress),
    Advanced(Progress),
    Finished(Progress),
}
pub trait Observer {
    /// Asks for a refresh of `agents` in the background. No agents means that only the index has to
    /// be cleared of excluded sessions. The caller holds no lock on the index during the call.
    fn search_needs_refresh(&self, _ctx: &Context, _agents: &BTreeSet<Agent>) {}
    /// Starts the clearing of dropped sessions in another process, and returns whether one has taken it
    /// on. The caller then answers at once, else it clears the index itself. It holds no lock on the
    /// index during the call. [`request_clearing`](crate::index::search_refresh::request_clearing)
    /// gives the lease with which the process calls [`run`](crate::index::search_refresh::run).
    fn start_clearing(&self, _ctx: &Context) -> bool {
        false
    }
    fn cold_search_match(&self, _key: &SessionKey, _snippet: Option<&str>) {}
    fn observe(&self, event: RefreshEvent);
}
#[derive(Copy, Clone)]
pub struct RefreshOptions<'a> {
    pub mode: RefreshMode,
    pub wait: Duration,
    pub build: BuildPolicy,
    pub observer: Option<&'a dyn Observer>,
}
#[derive(Copy, Clone)]
pub struct ForgetOptions<'a> {
    /// How long to wait for other processes before giving up, counted anew after each step.
    pub wait: Duration,
    pub observer: Option<&'a dyn Observer>,
}
impl RefreshOptions<'static> {
    pub const QUERY: Self = Self {
        mode: RefreshMode::Query,
        wait: Duration::from_secs(5),
        build: BuildPolicy::Inline,
        observer: None,
    };
    pub const FULL: Self = Self {
        mode: RefreshMode::Full,
        wait: Duration::from_secs(3600),
        build: BuildPolicy::Inline,
        observer: None,
    };
}
impl Default for RefreshOptions<'_> {
    fn default() -> Self {
        RefreshOptions::QUERY
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SourceRoot {
    /// Directory roots are protected as a whole.
    Directory(PathBuf),
    /// A file path whose parent directory is protected.
    ParentDirectory(PathBuf),
    /// `OpenCode` protects only the database and SQLite sidecars because `OPENCODE_DB` may point anywhere.
    FileWithSidecars(PathBuf),
}

impl SourceRoot {
    #[cfg(test)]
    const fn path(&self) -> &PathBuf {
        match self {
            Self::Directory(path) | Self::ParentDirectory(path) | Self::FileWithSidecars(path) => {
                path
            }
        }
    }
}

pub(crate) trait ProtectedRoots {
    fn source_roots(&self) -> Vec<SourceRoot>;
}
impl ProtectedRoots for Roots {
    fn source_roots(&self) -> Vec<SourceRoot> {
        let Self {
            antigravity_data,
            claude_projects,
            codex_sessions,
            codex_archived_sessions,
            codex_session_index,
            cursor_projects,
            cursor_chats,
            devin_sessions_db,
            droid_sessions,
            opencode_db,
            opencode_legacy_storage,
            pi_sessions,
            archive,
        } = self.clone();
        let mut roots = vec![
            SourceRoot::Directory(antigravity_data),
            SourceRoot::Directory(claude_projects),
            SourceRoot::Directory(codex_sessions),
            SourceRoot::Directory(codex_archived_sessions),
            SourceRoot::ParentDirectory(codex_session_index),
            SourceRoot::Directory(cursor_projects),
            SourceRoot::Directory(cursor_chats),
            SourceRoot::ParentDirectory(devin_sessions_db),
            SourceRoot::Directory(droid_sessions),
            SourceRoot::FileWithSidecars(opencode_db),
            SourceRoot::Directory(opencode_legacy_storage),
            SourceRoot::Directory(pi_sessions),
        ];
        if let Some(archive) = archive {
            roots.push(SourceRoot::Directory(archive));
        }
        roots
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Context {
    pub roots: Roots,
    pub index_dir: PathBuf,
    pub now_ms: Timestamp,
    pub cwd: PathBuf,
    pub time_zone: String,
    #[serde(default)]
    pub coverage: Coverage,
    #[serde(default)]
    pub coverage_explicit: bool,
    #[serde(default)]
    pub scratch_dir: Option<PathBuf>,
    #[serde(default)]
    pub exclusions: crate::Exclusions,
    #[serde(default, skip_serializing_if = "crate::config::Stores::is_empty")]
    pub stores: crate::config::Stores,
}
impl Context {
    pub(crate) fn reader_roots(&self) -> Roots {
        let roots = &self.roots;
        Roots {
            antigravity_data: self.cwd.join(&roots.antigravity_data),
            claude_projects: self.cwd.join(&roots.claude_projects),
            codex_sessions: self.cwd.join(&roots.codex_sessions),
            codex_archived_sessions: self.cwd.join(&roots.codex_archived_sessions),
            codex_session_index: self.cwd.join(&roots.codex_session_index),
            cursor_projects: self.cwd.join(&roots.cursor_projects),
            cursor_chats: self.cwd.join(&roots.cursor_chats),
            devin_sessions_db: self.cwd.join(&roots.devin_sessions_db),
            droid_sessions: self.cwd.join(&roots.droid_sessions),
            opencode_db: self.cwd.join(&roots.opencode_db),
            opencode_legacy_storage: self.cwd.join(&roots.opencode_legacy_storage),
            pi_sessions: self.cwd.join(&roots.pi_sessions),
            archive: roots.archive.as_ref().map(|path| self.cwd.join(path)),
        }
    }

    pub fn discovery(&self) -> slugline::DiscoveryContext {
        self.discovery_for(self.reader_roots())
    }

    pub(crate) fn discovery_for(&self, roots: Roots) -> slugline::DiscoveryContext {
        slugline::DiscoveryContext::new(roots, self.now_ms)
            .with_indexing()
            .with_exclusions(self.exclusions.clone())
    }
    pub fn new(
        roots: Roots,
        index_dir: PathBuf,
        cwd: PathBuf,
        now_ms: Timestamp,
        time_zone: String,
    ) -> Self {
        Self {
            roots,
            index_dir,
            now_ms,
            cwd,
            time_zone,
            coverage: Coverage::default(),
            coverage_explicit: false,
            scratch_dir: None,
            exclusions: crate::Exclusions::default(),
            stores: crate::config::Stores::default(),
        }
    }
    #[must_use]
    pub fn with_stores(self, stores: crate::config::Stores) -> Self {
        Self { stores, ..self }
    }
    #[must_use]
    pub fn with_coverage(self, coverage: Coverage, explicit: bool) -> Self {
        Self {
            coverage,
            coverage_explicit: explicit,
            ..self
        }
    }
    #[must_use]
    pub fn with_scratch_dir(self, scratch_dir: PathBuf) -> Self {
        Self {
            scratch_dir: Some(scratch_dir),
            ..self
        }
    }
    #[must_use]
    pub fn with_exclusions(self, exclusions: crate::Exclusions) -> Self {
        Self { exclusions, ..self }
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Envelope<T> {
    pub version: u32,
    pub incomplete: bool,
    pub diagnostics: Vec<Diagnostic>,
    pub data: Option<T>,
}
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexStats {
    pub discovered: u64,
    pub reused: u64,
    pub reparsed: u64,
    pub removed: u64,
    pub failed: u64,
    pub elapsed_ms: u64,
}
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForgetStats {
    pub removed: u64,
    pub indexes_removed: u64,
    /// List entries that matched no indexed session or stored parent link.
    pub unmatched: Vec<String>,
    /// Files in the index directory that slimetrail does not know, which it leaves alone.
    pub unrecognized_files: Vec<String>,
}
#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ForgetCheckStatus {
    Clear,
    Holds,
    NotChecked,
}
#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ForgetCheckReason {
    NotCleared,
    OtherIndexVersions,
    IndexBusy,
    IndexUnavailable,
}
#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForgetCheck {
    pub status: ForgetCheckStatus,
    pub sessions: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<ForgetCheckReason>,
}
impl ForgetCheck {
    #[must_use]
    pub const fn clear() -> Self {
        Self {
            status: ForgetCheckStatus::Clear,
            sessions: Some(0),
            reason: None,
        }
    }
    #[must_use]
    pub const fn holds(sessions: u64) -> Self {
        if sessions == 0 {
            return Self::clear();
        }
        Self {
            status: ForgetCheckStatus::Holds,
            sessions: Some(sessions),
            reason: None,
        }
    }
    #[must_use]
    pub const fn not_checked(reason: ForgetCheckReason) -> Self {
        Self {
            status: ForgetCheckStatus::NotChecked,
            sessions: None,
            reason: Some(reason),
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Projection {
    pub index_bytes: u64,
    pub millis: u64,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentEstimate {
    pub agent: Agent,
    pub sessions: u64,
    pub bytes: u64,
    pub compact: Projection,
    pub full: Projection,
}
impl AgentEstimate {
    pub const fn projection(&self, coverage: Coverage) -> &Projection {
        match coverage {
            Coverage::Compact => &self.compact,
            Coverage::Full => &self.full,
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobEstimate {
    pub agents: Vec<AgentEstimate>,
    pub coverage: Coverage,
    pub coverage_locked: bool,
}
#[derive(
    Debug, Copy, Clone, Default, PartialEq, Eq, Serialize, Deserialize, PartialOrd, Ord, Hash,
)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    Current,
    #[default]
    Siblings,
    Subtree,
    All,
}
#[derive(
    Debug, Copy, Clone, Default, PartialEq, Eq, Serialize, Deserialize, PartialOrd, Ord, Hash,
)]
#[serde(rename_all = "snake_case")]
pub enum Archived {
    #[default]
    Include,
    Only,
    Exclude,
}
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Filter {
    pub agents: BTreeSet<Agent>,
    pub cwd: PathBuf,
    pub scope: Scope,
    pub app: Option<String>,
    pub days: Option<u32>,
    pub kinds: BTreeSet<Kind>,
    pub archived: Archived,
    pub branch: Option<String>,
    pub sessions: BTreeSet<SessionKey>,
}
#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize, PartialOrd, Ord, Hash)]
#[serde(rename_all = "kebab-case")]
pub enum Sort {
    Score,
    Recent,
    LeastRecent,
    Oldest,
    FirstMatch,
}
#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize, PartialOrd, Ord, Hash)]
#[serde(rename_all = "snake_case")]
pub enum CaseMode {
    Smart,
    Sensitive,
    Insensitive,
}
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntryFilter {
    pub roles: BTreeSet<String>,
    pub human_only: bool,
    pub since: Option<Timestamp>,
    pub until: Option<Timestamp>,
}

impl EntryFilter {
    pub(crate) fn is_active(&self) -> bool {
        !self.roles.is_empty() || self.human_only || self.since.is_some() || self.until.is_some()
    }

    pub(crate) fn accepts(
        &self,
        role: &str,
        kind: &str,
        automated: bool,
        timestamp: Option<Timestamp>,
    ) -> bool {
        (self.roles.is_empty() || self.roles.contains(role))
            && (!self.human_only
                || (role == "user" && kind == Kind::Message.as_str() && !automated))
            && self
                .since
                .is_none_or(|since| timestamp.is_some_and(|ts| ts >= since))
            && self
                .until
                .is_none_or(|until| timestamp.is_some_and(|ts| ts < until))
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuerySet {
    #[serde(default)]
    pub more_patterns: Vec<String>,
    #[doc(hidden)]
    #[serde(skip)]
    pub explicit_input: bool,
    #[serde(default)]
    pub not_patterns: Vec<String>,
    #[serde(default)]
    pub all_match: bool,
}

impl QuerySet {
    #[doc(hidden)]
    pub fn validate_count(count: usize) -> crate::Result<()> {
        if count > 256 {
            return Err(crate::Error::InvalidArgument(
                "at most 256 distinct search patterns are supported".into(),
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchMode {
    #[default]
    Ranked,
    Count,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchOptions {
    pub filter: Filter,
    #[serde(default)]
    pub entry_filter: EntryFilter,
    #[serde(default)]
    pub with_locations: bool,
    pub query: String,
    #[serde(default)]
    pub patterns: QuerySet,
    #[serde(default)]
    pub mode: SearchMode,
    pub regex: bool,
    pub case_mode: CaseMode,
    pub whole_word: bool,
    pub sort: Sort,
    pub max_results: usize,
    pub max_snippets: usize,
    pub context_chars: usize,
}
pub type SearchHit = SearchHitWithSnippets<String>;

#[doc(hidden)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchHitWithSnippets<Snippet> {
    pub session: Session,
    pub score: u64,
    pub matches: u64,
    pub by_kind: BTreeMap<String, u64>,
    pub snippets: Vec<Snippet>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snippet_locations: Option<Vec<Option<u64>>>,
    pub first_match_at: Option<Timestamp>,
}
#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize, PartialOrd, Ord, Hash)]
#[serde(rename_all = "snake_case")]
pub enum ReadMode {
    Lite,
    Full,
    Log,
}
#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntryWindow {
    pub index: u64,
    pub context: u64,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadOptions {
    pub mode: ReadMode,
    pub offset: usize,
    pub max_chars: usize,
    #[serde(default)]
    pub window: Option<EntryWindow>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadPage {
    pub session: Session,
    pub mode: ReadMode,
    pub text: String,
    pub offset: usize,
    pub next_offset: Option<usize>,
    pub total_chars: usize,
    pub returned_chars: usize,
    pub truncated: bool,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TailOptions {
    pub max_entries: usize,
    pub kinds: BTreeSet<Kind>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TailResult {
    pub session: Session,
    pub entries: Vec<Entry>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimelineOptions {
    pub filter: Filter,
    pub since: Timestamp,
    pub until: Timestamp,
    pub idle_ms: u64,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Span {
    pub start: Timestamp,
    pub end: Timestamp,
    pub human_prompts: u64,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimelineSession {
    pub session: Session,
    pub spans: Vec<Span>,
    pub active_ms: u64,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimelineResult {
    pub sessions: Vec<TimelineSession>,
    pub daily_active_ms: BTreeMap<String, u64>,
}
pub type SearchResult = SearchResultWithSnippets<String>;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchTotal {
    pub sessions: u64,
    pub matches: u64,
    pub by_kind: BTreeMap<String, u64>,
}

#[doc(hidden)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchResultWithSnippets<Snippet> {
    pub query: String,
    pub agents: Vec<Agent>,
    pub sort: Sort,
    pub count: usize,
    pub results: Vec<SearchHitWithSnippets<Snippet>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patterns: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub all_match: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<SearchTotal>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_roots_cover_every_serialized_root_path() {
        let home = std::path::Path::new("/fixture/home");
        let roots = crate::resolve_roots(home, &BTreeMap::new()).unwrap();
        let serialized = serde_json::to_value(&roots).unwrap();
        let mut expected = serialized
            .as_object()
            .unwrap()
            .values()
            .filter_map(|value| value.as_str().map(str::to_owned))
            .collect::<BTreeSet<_>>();
        let actual = roots
            .source_roots()
            .iter()
            .map(|root| root.path().to_string_lossy().into_owned())
            .collect::<BTreeSet<_>>();
        expected.retain(|path| !path.is_empty());
        assert_eq!(actual, expected);
    }
}
