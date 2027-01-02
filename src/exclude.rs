use crate::{
    Agent, Diagnostic, Error, Result, Roots, SessionKey, paths::source_identity, sources::sqlite,
};
pub use slugline::Exclusions;
use std::{
    borrow::Cow,
    collections::{BTreeSet, HashMap},
    fs,
    io::ErrorKind,
    os::unix::ffi::OsStrExt,
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex},
};

fn roots_are_absolute(roots: &[Roots]) -> bool {
    let ok = |path: &Path| path.as_os_str().is_empty() || path.is_absolute();
    roots.iter().all(|root| {
        let Roots {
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
            antigravity_data,
        } = root;
        [
            claude_projects.as_path(),
            codex_sessions.as_path(),
            codex_archived_sessions.as_path(),
            codex_session_index.as_path(),
            cursor_projects.as_path(),
            cursor_chats.as_path(),
            devin_sessions_db.as_path(),
            droid_sessions.as_path(),
            opencode_db.as_path(),
            opencode_legacy_storage.as_path(),
            pi_sessions.as_path(),
            antigravity_data.as_path(),
        ]
        .into_iter()
        .all(ok)
            && archive.as_deref().is_none_or(ok)
    })
}

fn resolve_identities(roots: &[Roots], cwd: &Path) -> Option<Vec<Roots>> {
    roots
        .iter()
        .map(|root| crate::roots::matcher_root_identity(root, cwd).ok())
        .collect()
}

type CachedMatches = HashMap<SessionKey, Vec<(Vec<PathBuf>, Exclusions)>>;

pub(crate) struct MatchCache {
    exclusions: Exclusions,
    roots: Vec<Roots>,
    identities: Option<Vec<Roots>>,
    cwd: PathBuf,
    roots_absolute: bool,
    matched: Mutex<CachedMatches>,
}

enum CacheBinding {
    SameCwd(Arc<MatchCache>),
    AbsoluteDepsOnly(Arc<MatchCache>),
}

impl CacheBinding {
    fn cache(&self) -> Arc<MatchCache> {
        match self {
            Self::SameCwd(cache) | Self::AbsoluteDepsOnly(cache) => Arc::clone(cache),
        }
    }

    fn applies(&self, dependencies: &[PathBuf]) -> Option<&MatchCache> {
        match self {
            Self::SameCwd(cache) => Some(cache),
            Self::AbsoluteDepsOnly(cache) => dependencies
                .iter()
                .all(|path| path.is_absolute())
                .then_some(cache),
        }
    }
}

impl MatchCache {
    fn new(
        exclusions: &Exclusions,
        roots: Vec<Roots>,
        identities: Option<Vec<Roots>>,
        cwd: &Path,
    ) -> Self {
        let roots_absolute = roots_are_absolute(&roots);
        Self {
            exclusions: exclusions.clone(),
            roots,
            identities,
            cwd: cwd.to_path_buf(),
            roots_absolute,
            matched: Mutex::default(),
        }
    }

    fn matches_resolved(
        &self,
        exclusions: &Exclusions,
        safe_roots: &[Roots],
        cwd: &Path,
        active_identities: Option<&[Roots]>,
    ) -> bool {
        if self.exclusions != *exclusions
            || self.roots != safe_roots
            || !(self.cwd == cwd || self.roots_absolute)
        {
            return false;
        }
        matches!(
            (self.identities.as_deref(), active_identities),
            (Some(cached), Some(active)) if cached == active
        )
    }

    pub(crate) fn matches_identities(&self, expected: &[Roots]) -> bool {
        self.identities
            .as_deref()
            .is_some_and(|cached| cached == expected)
    }

    pub(crate) fn matches_scope(
        &self,
        exclusions: &Exclusions,
        roots: &[Roots],
        cwd: &Path,
    ) -> bool {
        if self.exclusions != *exclusions || self.roots.len() != roots.len() {
            return false;
        }
        let safe: Vec<Roots> = roots.iter().map(crate::roots::safe_matcher_root).collect();
        if self.roots != safe || !(self.cwd == cwd || self.roots_absolute) {
            return false;
        }
        let active = resolve_identities(&safe, cwd);
        self.matches_resolved(exclusions, &safe, cwd, active.as_deref())
    }

    fn bind_resolved(
        self: &Arc<Self>,
        exclusions: &Exclusions,
        safe_roots: &[Roots],
        cwd: &Path,
        active_identities: Option<&[Roots]>,
    ) -> Option<CacheBinding> {
        if !self.matches_resolved(exclusions, safe_roots, cwd, active_identities) {
            return None;
        }
        if self.cwd == cwd {
            Some(CacheBinding::SameCwd(Arc::clone(self)))
        } else if self.roots_absolute {
            Some(CacheBinding::AbsoluteDepsOnly(Arc::clone(self)))
        } else {
            None
        }
    }

    fn get(&self, key: &SessionKey, dependencies: &[PathBuf]) -> Option<Exclusions> {
        self.matched
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(key)?
            .iter()
            .find(|(deps, _)| deps.as_slice() == dependencies)
            .map(|(_, found)| found.clone())
    }

    fn insert(&self, key: &SessionKey, dependencies: &[PathBuf], found: &Exclusions) {
        let mut matched = self
            .matched
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entries = matched.entry(key.clone()).or_default();
        if let Some((_, existing)) = entries
            .iter_mut()
            .find(|(deps, _)| deps.as_slice() == dependencies)
        {
            existing.clone_from(found);
        } else {
            entries.push((dependencies.to_vec(), found.clone()));
        }
        drop(matched);
    }
}

fn resolve_with_parents(
    path: &Path,
    cwd: &Path,
    parents: Option<&mut HashMap<PathBuf, Option<PathBuf>>>,
) -> Option<PathBuf> {
    if let Some(parents) = parents
        && !path.as_os_str().as_bytes().ends_with(b"/")
        && matches!(path.components().next_back(), Some(Component::Normal(_)))
        && let (Some(parent), Some(file_name)) = (path.parent(), path.file_name())
        && !parent.as_os_str().is_empty()
    {
        let canonical_parent = if let Some(cached) = parents.get(parent) {
            cached.as_ref()?
        } else {
            parents
                .entry(parent.to_path_buf())
                .or_insert_with(|| source_identity(parent, cwd).ok())
                .as_ref()?
        };
        let absolute: Cow<'_, Path> = if path.is_absolute() {
            Cow::Borrowed(path)
        } else {
            Cow::Owned(cwd.join(path))
        };
        match fs::symlink_metadata(&absolute) {
            Ok(meta) if !meta.file_type().is_symlink() => {
                return Some(canonical_parent.join(file_name));
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {
                return Some(canonical_parent.join(file_name));
            }
            _ => {}
        }
    }
    source_identity(path, cwd).ok()
}

/// Pass-local cache for resolving Antigravity store membership without repeating component-wise
/// `realpath` syscalls. Callers must use one `cwd` and one `MultiMatcher` per `namespace`.
#[derive(Default)]
pub(crate) struct StoreResolver {
    parents: HashMap<PathBuf, Option<PathBuf>>,
    stores: HashMap<String, HashMap<PathBuf, Option<usize>>>,
}

impl StoreResolver {
    pub(crate) fn resolve_in<'m>(
        &mut self,
        matcher: &'m MultiMatcher<'_>,
        namespace: &str,
        path: &Path,
    ) -> Option<&'m Path> {
        if !matcher.has_antigravity_store() {
            return None;
        }
        if let Some(index) = self.stores.get(namespace).and_then(|map| map.get(path)) {
            return index.map(|i| matcher.matchers[i].store.as_path());
        }
        let index = matcher.antigravity_store_index(path, Some(&mut self.parents));
        let map = if let Some(map) = self.stores.get_mut(namespace) {
            map
        } else {
            self.stores.entry(namespace.to_owned()).or_default()
        };
        map.insert(path.to_path_buf(), index);
        index.map(|i| matcher.matchers[i].store.as_path())
    }
}

struct MatcherStore<'a> {
    store: PathBuf,
    normalized: PathBuf,
    leaf_canonical_parent: Option<PathBuf>,
    canonical: Option<PathBuf>,
    matcher: slugline::ExclusionMatcher<'a>,
}

impl MatcherStore<'_> {
    fn matches_lexical(&self, normalized_path: &Path) -> Option<usize> {
        if self.store.as_os_str().is_empty() {
            return None;
        }
        let direct = normalized_path
            .starts_with(&self.normalized)
            .then(|| self.normalized.components().count());
        let via_parent = self.leaf_canonical_parent.as_deref().and_then(|leaf| {
            normalized_path
                .starts_with(leaf)
                .then(|| leaf.components().count())
        });
        direct.max(via_parent)
    }
}

pub(crate) struct MultiMatcher<'a> {
    /// Each with its Antigravity folder and resolved identity at construction time.
    matchers: Vec<MatcherStore<'a>>,
    cache: Option<CacheBinding>,
    cwd: PathBuf,
}

impl<'a> MultiMatcher<'a> {
    pub(crate) fn new(exclusions: &'a Exclusions, roots: &[Roots], cwd: &Path) -> Self {
        let safe: Vec<Roots> = roots.iter().map(crate::roots::safe_matcher_root).collect();
        Self::build_safe(exclusions, &safe, None, cwd, None)
    }

    pub(crate) fn cached(exclusions: &'a Exclusions, roots: &[Roots], cwd: &Path) -> Self {
        let safe: Vec<Roots> = roots.iter().map(crate::roots::safe_matcher_root).collect();
        let identities = resolve_identities(&safe, cwd);
        let cache = CacheBinding::SameCwd(Arc::new(MatchCache::new(
            exclusions,
            safe.clone(),
            identities.clone(),
            cwd,
        )));
        Self::build_safe(exclusions, &safe, identities.as_deref(), cwd, Some(cache))
    }

    #[cfg(test)]
    pub(crate) fn with_cache(
        exclusions: &'a Exclusions,
        roots: &[Roots],
        cwd: &Path,
        cache: &Arc<MatchCache>,
    ) -> Self {
        let safe: Vec<Roots> = roots.iter().map(crate::roots::safe_matcher_root).collect();
        let identities = resolve_identities(&safe, cwd);
        let binding = cache.bind_resolved(exclusions, &safe, cwd, identities.as_deref());
        Self::build_safe(exclusions, &safe, identities.as_deref(), cwd, binding)
    }

    pub(crate) fn try_with_cache(
        exclusions: &'a Exclusions,
        roots: &[Roots],
        cwd: &Path,
        cache: &Arc<MatchCache>,
    ) -> Option<Self> {
        let safe: Vec<Roots> = roots.iter().map(crate::roots::safe_matcher_root).collect();
        if cache.exclusions != *exclusions
            || cache.roots != safe
            || !(cache.cwd == cwd || cache.roots_absolute)
        {
            return None;
        }
        let identities = resolve_identities(&safe, cwd);
        let binding = cache.bind_resolved(exclusions, &safe, cwd, identities.as_deref())?;
        Some(Self::build_safe(
            exclusions,
            &safe,
            identities.as_deref(),
            cwd,
            Some(binding),
        ))
    }

    fn build_safe(
        exclusions: &'a Exclusions,
        roots: &[Roots],
        identities: Option<&[Roots]>,
        cwd: &Path,
        cache: Option<CacheBinding>,
    ) -> Self {
        let matchers = roots
            .iter()
            .enumerate()
            .map(|(idx, safe)| {
                let store = safe.antigravity_data.clone();
                let normalized = if store.as_os_str().is_empty() {
                    PathBuf::new()
                } else {
                    crate::paths::normalized(&store, cwd)
                };
                let leaf_canonical_parent = if store.as_os_str().is_empty() {
                    None
                } else {
                    normalized.file_name().and_then(|name| {
                        let parent = normalized.parent().filter(|p| !p.as_os_str().is_empty())?;
                        Some(source_identity(parent, cwd).ok()?.join(name))
                    })
                };
                let canonical = if store.as_os_str().is_empty() {
                    None
                } else if let Some(resolved) = identities {
                    Some(resolved[idx].antigravity_data.clone())
                } else {
                    source_identity(&store, cwd).ok()
                };
                MatcherStore {
                    store,
                    normalized,
                    leaf_canonical_parent,
                    canonical,
                    matcher: exclusions.matcher(safe, cwd),
                }
            })
            .collect();
        Self {
            matchers,
            cache,
            cwd: cwd.to_path_buf(),
        }
    }

    pub(crate) fn cache(&self) -> Option<Arc<MatchCache>> {
        self.cache.as_ref().map(CacheBinding::cache)
    }

    pub(crate) fn matching(&self, key: &SessionKey, dependencies: &[PathBuf]) -> Exclusions {
        let cache = self
            .cache
            .as_ref()
            .and_then(|binding| binding.applies(dependencies));
        if let Some(cache) = cache
            && let Some(found) = cache.get(key, dependencies)
        {
            return found;
        }
        let found = self
            .matchers
            .iter()
            .fold(Exclusions::default(), |acc, entry| {
                acc.union(entry.matcher.matching(key, dependencies))
            });
        if let Some(cache) = cache {
            cache.insert(key, dependencies, &found);
        }
        found
    }

    fn has_antigravity_store(&self) -> bool {
        self.matchers
            .iter()
            .any(|entry| !entry.store.as_os_str().is_empty())
    }

    fn antigravity_store_index(
        &self,
        path: &Path,
        parents: Option<&mut HashMap<PathBuf, Option<PathBuf>>>,
    ) -> Option<usize> {
        if !self.has_antigravity_store() {
            return None;
        }
        let resolved = resolve_with_parents(path, &self.cwd, parents)?;
        let normalized_path = crate::paths::normalized(path, &self.cwd);
        let innermost_lexical = self
            .matchers
            .iter()
            .filter_map(|entry| {
                entry
                    .matches_lexical(&normalized_path)
                    .map(|depth| (depth, entry))
            })
            .max_by_key(|(depth, _)| *depth)
            .map(|(_, entry)| entry);
        if let Some(entry) = innermost_lexical
            && entry
                .canonical
                .as_deref()
                .is_none_or(|canonical| !resolved.starts_with(canonical))
        {
            return None;
        }
        self.matchers
            .iter()
            .enumerate()
            .filter(|(_, entry)| {
                !entry.store.as_os_str().is_empty()
                    && entry
                        .canonical
                        .as_deref()
                        .is_some_and(|canonical| resolved.starts_with(canonical))
            })
            .max_by_key(|(_, entry)| {
                entry
                    .canonical
                    .as_deref()
                    .map_or(0, |canonical| canonical.components().count())
            })
            .map(|(idx, _)| idx)
    }

    /// The innermost Antigravity folder that holds `path`.
    pub(crate) fn antigravity_store(&self, path: &Path) -> Option<&Path> {
        self.antigravity_store_index(path, None)
            .map(|idx| self.matchers[idx].store.as_path())
    }

    /// The entries that cover the conversation in the folder that holds `source`. Another folder can
    /// hold a conversation with the same ID. For a file outside every folder, any of them counts.
    pub(crate) fn matching_beside(&self, source: &Path, key: &SessionKey) -> Exclusions {
        self.matching_in(self.antigravity_store(source), key)
    }

    /// `None` stands for all folders.
    pub(crate) fn matching_in(&self, store: Option<&Path>, key: &SessionKey) -> Exclusions {
        self.matchers
            .iter()
            .filter(|entry| store.is_none_or(|store| entry.store == store))
            .fold(Exclusions::default(), |acc, entry| {
                acc.union(entry.matcher.matching(key, &[]))
            })
    }

    /// Whether Slugline leaves out the summaries that all conversations of a folder share. It does so
    /// too if the folder for its database copies is listed.
    pub(crate) fn hides_antigravity_summaries(&self, staging: &Path) -> bool {
        self.matchers.iter().any(|entry| {
            let mut paths = sqlite::dependencies(&entry.store.join("conversation_summaries.db"));
            paths.push(staging.to_path_buf());
            paths
                .iter()
                .any(|path| !entry.matcher.matching_path(path).is_empty())
        })
    }

    pub(crate) fn matching_path(&self, path: &Path) -> Exclusions {
        self.matchers
            .iter()
            .fold(Exclusions::default(), |acc, entry| {
                acc.union(entry.matcher.matching_path(path))
            })
    }
}
pub fn load(path: &Path) -> Result<Exclusions> {
    Exclusions::load(path).map_err(|error| {
        let reason = match error {
            slugline::Error::InvalidArgument(reason) => reason,
            slugline::Error::Io { source, .. } => source.to_string(),
            other => other.to_string(),
        };
        Error::InvalidArgument(format!("invalid exclude file {}: {reason}", path.display()))
    })
}
pub(crate) fn check(list: &Exclusions, key: &SessionKey) -> Result<()> {
    if list.lists(key) {
        return Err(Error::InvalidArgument(format!(
            "session {} is on the exclusion list",
            key.reference()
        )));
    }
    Ok(())
}
const NAMED: usize = 20;

pub(crate) const LEFT_OUT: &str = "Sessions or files on the exclusion list were left out";

pub(crate) fn note(message: String) -> Diagnostic {
    Diagnostic {
        agent: None,
        source: None,
        code: "sessions_excluded".into(),
        message,
    }
}

fn named(entries: &[String]) -> String {
    let more = entries.len().saturating_sub(NAMED);
    let shown = entries[..entries.len() - more].join(", ");
    if more == 0 {
        shown
    } else {
        format!("{shown} and {more} more")
    }
}

/// Tracks matched exclusions, skipped folders and stores checked during one run.
#[derive(Debug, Default)]
pub struct Matches {
    entries: Exclusions,
    folders: bool,
    agents: BTreeSet<Agent>,
}

impl Matches {
    pub(crate) fn add(&mut self, other: &slugline::ExclusionMatches) {
        self.add_entries(&other.entries);
        self.folders |= other.folders;
    }
    pub(crate) fn add_entries(&mut self, entries: &Exclusions) {
        self.entries = std::mem::take(&mut self.entries).union(entries.clone());
    }
    pub(crate) fn add_store(&mut self, agent: Agent) {
        self.agents.insert(agent);
    }

    /// Reports omissions and unmatched exclusions in the stores checked.
    pub(crate) fn describe(
        &self,
        left_out: bool,
        ctx: &crate::Context,
        matcher_roots: &[Roots],
        resolved: &crate::roots::ResolvedStores,
    ) -> Option<String> {
        let rest = ctx.exclusions.without(&self.entries);
        let (paths, sessions): (Vec<_>, Vec<_>) = rest
            .entries()
            .into_iter()
            .partition(|s| Path::new(s).is_absolute());
        let sessions: Vec<_> = sessions
            .into_iter()
            .filter(|s| {
                s.parse::<SessionKey>()
                    .is_ok_and(|key| self.agents.contains(&key.agent))
            })
            .collect();
        let skipped_stores: Vec<PathBuf> = if paths.is_empty() || self.agents.is_empty() {
            Vec::new()
        } else {
            Agent::ALL
                .iter()
                .filter(|agent| !self.agents.contains(agent))
                .flat_map(|agent| resolved.store_dirs(ctx, *agent))
                .filter_map(|store| source_identity(&store, &ctx.cwd).ok())
                .collect()
        };
        let paths: Vec<_> = paths
            .into_iter()
            .filter(|s| {
                !self.agents.is_empty()
                    && !skipped_stores
                        .iter()
                        .any(|store| Path::new(s).starts_with(store))
            })
            .collect();
        let matched = (!paths.is_empty() && !self.entries.is_empty())
            .then(|| MultiMatcher::new(&self.entries, matcher_roots, &ctx.cwd));
        let paths: Vec<_> = paths
            .into_iter()
            .filter(|s| {
                matched
                    .as_ref()
                    .is_none_or(|matched| matched.matching_path(Path::new(s)).is_empty())
                    || fs::symlink_metadata(s).is_err()
            })
            .collect();
        // A skipped folder may contain a session with an otherwise unmatched ID.
        let (unmatched, unclear) = if self.folders {
            (paths, sessions)
        } else {
            ([sessions, paths].concat(), Vec::new())
        };
        let parts = [
            left_out.then(|| LEFT_OUT.to_owned()),
            (!unmatched.is_empty())
                .then(|| {
                    format!(
                        "List entries that matched nothing in the stores this run looked at: {}",
                        named(&unmatched)
                    )
                }),
            (!unclear.is_empty()).then(|| {
                format!(
                    "List entries that matched nothing in those stores outside the folders left out: {}",
                    named(&unclear)
                )
            }),
        ];
        let message = parts.into_iter().flatten().collect::<Vec<_>>().join(". ");
        (!message.is_empty()).then_some(message)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::context;
    use std::os::unix::fs::symlink;

    fn path_hidden(matcher: &slugline::ExclusionMatcher<'_>, path: &Path) -> bool {
        !matcher.matching_path(path).is_empty()
    }
    fn list(sessions: &[&str], paths: &[&Path]) -> Exclusions {
        let list = serde_json::json!({"version": 1, "sessions": sessions, "paths": paths});
        Exclusions::parse(list.to_string().as_bytes()).unwrap()
    }

    #[test]
    fn a_list_needs_every_key_and_accepts_nothing_else() {
        let valid = r#"{"version": 1, "sessions": ["claude:one"], "paths": ["/fixture/a"]}"#;
        let key = SessionKey {
            agent: Agent::Claude,
            id: "one".into(),
        };
        assert_eq!(
            Exclusions::parse(valid.as_bytes()).unwrap(),
            Exclusions::new([key].into(), ["/fixture/a".into()]).unwrap()
        );
        for (bad, reason) in [
            ("", "not a JSON object"),
            ("[1, [], []]", "not a JSON object"),
            ("{\"version\": 1", "invalid exclusion list"),
            (
                r#"{"version": 1, "sessions": [], "paths": []} x"#,
                "invalid exclusion list",
            ),
            (r#"{"sessions": [], "paths": []}"#, "invalid exclusion list"),
            (r#"{"version": 1, "paths": []}"#, "invalid exclusion list"),
            (
                r#"{"version": 1, "sessions": []}"#,
                "invalid exclusion list",
            ),
            (
                r#"{"version": 1, "sessions": [], "paths": [], "note": 1}"#,
                "invalid exclusion list",
            ),
            (
                r#"{"version": 1, "version": 1, "sessions": [], "paths": []}"#,
                "invalid exclusion list",
            ),
            (
                r#"{"version": 2, "sessions": [], "paths": []}"#,
                "unsupported version 2",
            ),
            (
                r#"{"version": "1", "sessions": [], "paths": []}"#,
                "invalid exclusion list",
            ),
            (
                r#"{"version": 1, "sessions": null, "paths": []}"#,
                "invalid exclusion list",
            ),
            (
                r#"{"version": 1, "sessions": ["other:one"], "paths": []}"#,
                "invalid session reference",
            ),
            (
                r#"{"version": 1, "sessions": ["claude:"], "paths": []}"#,
                "invalid session",
            ),
            (
                r#"{"version": 1, "sessions": ["one"], "paths": []}"#,
                "invalid session",
            ),
            (
                r#"{"version": 1, "sessions": [], "paths": ["a/b"]}"#,
                "path is not absolute: a/b",
            ),
            (
                r#"{"version": 1, "sessions": [], "paths": [""]}"#,
                "path is not absolute",
            ),
        ] {
            let message = Exclusions::parse(bad.as_bytes()).unwrap_err().to_string();
            assert!(message.contains(reason), "{bad}: {message}");
        }
    }

    #[test]
    fn a_stored_list_is_checked_when_it_is_read_back() {
        let stored = list(&["claude:one"], &[Path::new("/fixture/a")]);
        let text = serde_json::to_string(&stored).unwrap();
        assert_eq!(serde_json::from_str::<Exclusions>(&text).unwrap(), stored);
        for (valid, broken) in [("/fixture/a", "a"), ("one", "")] {
            let error = serde_json::from_str::<Exclusions>(&text.replace(valid, broken));
            assert!(error.is_err(), "{broken:?}");
        }
    }

    #[test]
    fn a_mistyped_session_id_is_refused() {
        let parse = |session: &str| {
            let list = serde_json::json!({"version": 1, "sessions": [session], "paths": []});
            Exclusions::parse(list.to_string().as_bytes())
        };
        for good in ["claude:one-2_B", "devin:one-two", "devin:one/agent-2"] {
            assert!(parse(good).is_ok(), "{good}");
        }
        for bad in [
            "claude:claude:one",
            "claude:{one}",
            "claude:\"one\"",
            "claude:one*",
            "claude:one\u{200B}",
            "claude: one",
            "claude:one\n",
            "claude:one.jsonl",
            "claude:one/two",
            "devin:one/",
            "devin:/two",
            "devin:one/two/three",
        ] {
            let message = parse(bad).unwrap_err().to_string();
            assert!(message.contains("invalid session"), "{bad:?}: {message}");
        }
    }

    #[test]
    fn a_session_hides_every_name_below_a_store_root_that_contains_its_id() {
        let ctx = context(Path::new("/fixture/abc-1/home"));
        let policy = list(&["claude:abc-1"], &[]);
        let guard = policy.matcher(&ctx.roots, &ctx.cwd);
        let archive = ctx.roots.archive.as_ref().unwrap();
        for hidden in [
            ctx.roots.claude_projects.join("app/abc-1.jsonl"),
            ctx.roots
                .claude_projects
                .join("app/abc-1/subagents/agent-2.jsonl"),
            archive.join("label/2026_abc-1.jsonl"),
            ctx.roots.codex_sessions.join("rollout-abc-1.jsonl.zst"),
        ] {
            assert!(path_hidden(&guard, &hidden), "{}", hidden.display());
        }
        for shown in [
            ctx.roots.claude_projects.clone(),
            ctx.roots.claude_projects.join("app/abc-2.jsonl"),
            ctx.roots.devin_sessions_db.clone(),
        ] {
            assert!(!path_hidden(&guard, &shown), "{}", shown.display());
        }
    }

    #[test]
    fn a_path_covers_itself_and_what_is_under_it_through_symlinks_on_either_side() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        let alias = dir.path().join("alias");
        fs::create_dir_all(real.join("project")).unwrap();
        symlink(&real, &alias).unwrap();
        let ctx = context(dir.path());
        for (listed, seen) in [(&real, &alias), (&alias, &real)] {
            for spelled in ["project", "project/", "other/../project"] {
                let policy = list(&[], &[&listed.join(spelled)]);
                let guard = policy.matcher(&ctx.roots, &ctx.cwd);
                assert!(path_hidden(&guard, &seen.join("project")));
                assert!(path_hidden(&guard, &seen.join("project/deep/one.jsonl")));
                assert!(!path_hidden(&guard, &seen.join("project-two/one.jsonl")));
                assert!(!path_hidden(&guard, seen));
            }
        }
    }

    #[test]
    fn the_entries_that_match_a_session_are_the_ones_that_hide_it() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        let real = ctx.roots.claude_projects.join("app");
        fs::create_dir_all(&real).unwrap();
        let alias = dir.path().join("alias");
        symlink(&real, &alias).unwrap();
        let chat = ctx.roots.cursor_chats.join("hash/chat-1");
        let paths: [&Path; 5] = [
            &alias.join("one.jsonl"),
            &real,
            &chat,
            &ctx.roots.codex_sessions.join("rollout.jsonl.zst"),
            &dir.path().join("elsewhere"),
        ];
        let all = list(
            &["claude:one", "devin:two", "pi:app", "claude:missing"],
            &paths,
        );
        let guard = all.matcher(&ctx.roots, &ctx.cwd);
        let entries: Vec<_> = all
            .entries()
            .into_iter()
            .map(|name| {
                if Path::new(&name).is_absolute() {
                    list(&[], &[Path::new(&name)])
                } else {
                    list(&[&name], &[])
                }
            })
            .collect();
        for (agent, id, dependency, count) in [
            (Agent::Claude, "one", real.join("one.jsonl"), 4),
            (Agent::Claude, "other", real.join("other.jsonl"), 2),
            (Agent::Devin, "two/child", dir.path().join("devin.db"), 1),
            (Agent::Cursor, "chat-1", dir.path().join("t.jsonl"), 1),
            (
                Agent::Codex,
                "x",
                ctx.roots.codex_sessions.join("rollout.jsonl"),
                1,
            ),
            (Agent::Pi, "free", dir.path().join("free.jsonl"), 0),
        ] {
            let key = SessionKey {
                agent,
                id: id.into(),
            };
            let dependencies = [dependency];
            let matching = guard.matching(&key, &dependencies);
            assert_eq!(matching.entries().len(), count, "{id}");
            for entry in &entries {
                assert_eq!(
                    !entry
                        .matching(&ctx.roots, &ctx.cwd, &key, &dependencies)
                        .is_empty(),
                    matching.covers(entry),
                    "{id}: {entry:?}"
                );
            }
        }
    }

    #[test]
    fn a_missing_path_is_kept_as_written() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        let gone = dir.path().join("gone/one.jsonl");
        let policy = list(&[], &[&gone]);
        let guard = policy.matcher(&ctx.roots, &ctx.cwd);
        assert!(path_hidden(&guard, &gone));
    }

    #[test]
    fn a_rollout_and_its_compressed_copy_are_one_path() {
        let ctx = context(Path::new("/fixture"));
        let plain = ctx.roots.codex_sessions.join("one.jsonl");
        let compressed = ctx.roots.codex_sessions.join("one.jsonl.zst");
        for listed in [&plain, &compressed] {
            let policy = list(&[], &[listed]);
            let guard = policy.matcher(&ctx.roots, &ctx.cwd);
            assert!(path_hidden(&guard, &plain) && path_hidden(&guard, &compressed));
        }
    }

    #[test]
    fn a_devin_session_takes_its_subagents_with_it() {
        let key = |id: &str| SessionKey {
            agent: Agent::Devin,
            id: id.into(),
        };
        let parent = list(&["devin:one"], &[]);
        assert!(parent.lists(&key("one")) && parent.lists(&key("one/child")));
        let child = list(&["devin:one/child"], &[]);
        assert!(child.lists(&key("one/child")) && !child.lists(&key("one")));
    }

    fn claude_fixture(dir: &Path, name: &str) -> (Vec<Roots>, PathBuf, PathBuf) {
        let store = dir.join(name);
        let file = store.join(".claude/projects/app/abc-1.jsonl");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "{}\n").unwrap();
        (vec![context(&store).roots], store, file)
    }

    fn one_key() -> SessionKey {
        SessionKey {
            agent: Agent::Claude,
            id: "one".into(),
        }
    }

    #[test]
    fn a_shared_match_cache_never_answers_for_a_different_list() {
        let dir = tempfile::tempdir().unwrap();
        let (roots, store, file) = claude_fixture(dir.path(), "store-a");
        let key = one_key();
        let empty = list(&[], &[]);
        let id_list = list(&["claude:one"], &[]);
        let path_list = list(&[], &[&file]);
        let warm = MultiMatcher::cached(&empty, &roots, &store);
        assert!(warm.matching(&key, std::slice::from_ref(&file)).is_empty());
        let cache = warm.cache().unwrap();

        let other_id = MultiMatcher::with_cache(&id_list, &roots, &store, &cache);
        assert_eq!(
            other_id.matching(&key, std::slice::from_ref(&file)),
            id_list
        );
        let other_path = MultiMatcher::with_cache(&path_list, &roots, &store, &cache);
        assert!(
            !other_path
                .matching(&key, std::slice::from_ref(&file))
                .is_empty()
        );
    }

    #[test]
    fn a_shared_match_cache_distinguishes_recorded_inode_identities() {
        let dir = tempfile::tempdir().unwrap();
        let (roots, store, _) = claude_fixture(dir.path(), "store-a");
        let key = one_key();
        let replaced = dir.path().join("replaced.jsonl");
        let next = dir.path().join("next.jsonl");
        fs::write(&replaced, "first\n").unwrap();
        let listed_before =
            Exclusions::load(&write_exclude_file(dir.path(), "before.json", &replaced)).unwrap();
        fs::write(&next, "second\n").unwrap();
        fs::rename(&next, &replaced).unwrap();
        let listed_after =
            Exclusions::load(&write_exclude_file(dir.path(), "after.json", &replaced)).unwrap();
        assert_ne!(listed_before, listed_after);
        let hardlink = dir.path().join("hardlink.jsonl");
        fs::hard_link(&replaced, &hardlink).unwrap();

        let warm = MultiMatcher::cached(&listed_before, &roots, &store);
        assert!(
            warm.matching(&key, std::slice::from_ref(&hardlink))
                .is_empty()
        );
        let after = MultiMatcher::with_cache(&listed_after, &roots, &store, &warm.cache().unwrap());
        assert!(
            !after
                .matching(&key, std::slice::from_ref(&hardlink))
                .is_empty()
        );
    }

    #[test]
    fn a_shared_match_cache_never_answers_for_a_different_store() {
        let dir = tempfile::tempdir().unwrap();
        let (roots_a, store_a, _) = claude_fixture(dir.path(), "store-a");
        let (roots_b, store_b, file_b) = claude_fixture(dir.path(), "store-b");
        let key = one_key();
        let id_in_path = list(&["claude:abc-1"], &[]);
        let warm_store = MultiMatcher::cached(&id_in_path, &roots_a, &store_a);
        assert!(
            warm_store
                .matching(&key, std::slice::from_ref(&file_b))
                .is_empty()
        );
        let other_store = MultiMatcher::with_cache(
            &id_in_path,
            &roots_b,
            &store_b,
            &warm_store.cache().unwrap(),
        );
        assert_eq!(
            other_store.matching(&key, std::slice::from_ref(&file_b)),
            id_in_path
        );
    }

    #[test]
    fn a_shared_match_cache_never_answers_for_a_different_dependency_slice() {
        let dir = tempfile::tempdir().unwrap();
        let (roots_a, store_a, file_a) = claude_fixture(dir.path(), "store-a");
        let file_b = roots_a[0].claude_projects.join("app/b.jsonl");
        let key = one_key();
        let path_list = list(&[], &[&file_b]);
        let matcher = MultiMatcher::cached(&path_list, &roots_a, &store_a);
        assert!(
            matcher
                .matching(&key, std::slice::from_ref(&file_a))
                .is_empty()
        );
        assert_eq!(matcher.matching(&key, &[file_a, file_b]), path_list);
    }

    #[test]
    fn a_shared_match_cache_reuses_hits_with_absolute_roots_and_dependencies() {
        let dir = tempfile::tempdir().unwrap();
        let (roots, store, _) = claude_fixture(dir.path(), "store-a");
        let target_a = dir.path().join("target-a.jsonl");
        let target_b = dir.path().join("target-b.jsonl");
        fs::write(&target_a, "{}\n").unwrap();
        fs::write(&target_b, "{}\n").unwrap();
        let link = dir.path().join("link.jsonl");
        symlink(&target_a, &link).unwrap();
        let path_list = list(&[], &[&target_b]);
        let key = one_key();

        let warm = MultiMatcher::cached(&path_list, &roots, Path::new("/"));
        assert!(warm.matching(&key, std::slice::from_ref(&link)).is_empty());
        let cache = warm.cache().unwrap();
        assert!(cache.matches_scope(&path_list, &roots, &store));

        // Flip symlink after seeding: cached matcher serves the hit, uncached sees the new target.
        fs::remove_file(&link).unwrap();
        symlink(&target_b, &link).unwrap();
        let reused = MultiMatcher::with_cache(&path_list, &roots, &store, &cache);
        assert!(
            reused
                .matching(&key, std::slice::from_ref(&link))
                .is_empty()
        );
        let fresh = MultiMatcher::new(&path_list, &roots, &store);
        assert!(!fresh.matching(&key, std::slice::from_ref(&link)).is_empty());
    }

    #[test]
    fn a_shared_match_cache_checks_cwd_for_relative_dependencies() {
        let dir = tempfile::tempdir().unwrap();
        let (roots_a, store_a, file_a) = claude_fixture(dir.path(), "store-a");
        let (_, store_b, _) = claude_fixture(dir.path(), "store-b");
        let key = one_key();
        let path_list = list(&[], &[&file_a]);
        let rel = PathBuf::from(".claude/projects/app/abc-1.jsonl");
        let warm_rel = MultiMatcher::cached(&path_list, &roots_a, &store_b);
        assert!(
            warm_rel
                .matching(&key, std::slice::from_ref(&rel))
                .is_empty()
        );
        let other_cwd =
            MultiMatcher::with_cache(&path_list, &roots_a, &store_a, &warm_rel.cache().unwrap());
        assert!(
            !other_cwd
                .matching(&key, std::slice::from_ref(&rel))
                .is_empty()
        );
    }

    #[test]
    fn a_shared_match_cache_checks_cwd_for_relative_roots_even_with_absolute_dependencies() {
        let dir = tempfile::tempdir().unwrap();
        let rel_root = Path::new("rel-store");
        let roots = [context(rel_root).roots];
        let dir_a = dir.path().join("a");
        let dir_b = dir.path().join("b");
        let file = dir_a.join("rel-store/.claude/projects/app/abc-1.jsonl");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::create_dir_all(&dir_b).unwrap();
        fs::write(&file, "{}\n").unwrap();
        let id_list = list(&["claude:abc-1"], &[]);
        let key = one_key();

        let warm = MultiMatcher::cached(&id_list, &roots, &dir_b);
        assert!(warm.matching(&key, std::slice::from_ref(&file)).is_empty());
        let other = MultiMatcher::with_cache(&id_list, &roots, &dir_a, &warm.cache().unwrap());
        assert_eq!(other.matching(&key, std::slice::from_ref(&file)), id_list);
    }

    #[test]
    fn a_shared_match_cache_checks_all_roots_and_updates_existing_entries() {
        let dir = tempfile::tempdir().unwrap();
        let (mut roots_a, store_a, file_a) = claude_fixture(dir.path(), "store-a");
        let (mut roots_b, _, file_b) = claude_fixture(dir.path(), "store-b");
        roots_b[0].archive = Some(PathBuf::from("rel-archive"));
        roots_a.push(roots_b[0].clone());
        let key = one_key();
        let list_a = list(&["claude:abc-1"], &[]);
        let cache = MultiMatcher::cached(&list_a, &roots_a, &store_a)
            .cache()
            .unwrap();
        assert!(!cache.matches_scope(&list_a, &roots_a, Path::new("/")));
        assert!(!cache.matches_scope(&list_a, &roots_a[..1], &store_a));
        cache.insert(&key, std::slice::from_ref(&file_a), &Exclusions::default());
        cache.insert(&key, std::slice::from_ref(&file_a), &list_a);
        assert_eq!(cache.get(&key, std::slice::from_ref(&file_a)), Some(list_a));
        assert_eq!(cache.get(&key, std::slice::from_ref(&file_b)), None);
    }

    fn write_exclude_file(dir: &Path, name: &str, path: &Path) -> PathBuf {
        let file = dir.join(name);
        let body = serde_json::json!({"version": 1, "sessions": [], "paths": [path]});
        fs::write(&file, body.to_string()).unwrap();
        file
    }

    #[test]
    fn matches_scope_rejects_relative_roots_with_different_cwd() {
        let roots = [context(Path::new("rel-store")).roots];
        let policy = list(&["claude:one"], &[]);
        let cache = MultiMatcher::cached(&policy, &roots, Path::new("/a"))
            .cache()
            .unwrap();
        assert!(cache.matches_scope(&policy, &roots, Path::new("/a")));
        assert!(!cache.matches_scope(&policy, &roots, Path::new("/b")));
    }

    fn antigravity_db(store: &Path, id: &str) -> PathBuf {
        let db = store.join("conversations").join(format!("{id}.db"));
        fs::create_dir_all(db.parent().unwrap()).unwrap();
        fs::write(&db, "").unwrap();
        db
    }

    fn antigravity_roots(store: &Path) -> Roots {
        let mut roots = context(store).roots;
        roots.antigravity_data = store.to_path_buf();
        roots
    }

    #[test]
    fn match_cache_requires_literal_roots_and_rejects_flipped_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(dir.path()).unwrap();
        let real_a = base.join("real-a");
        let real_b = base.join("real-b");
        let link = base.join("link");
        let db_a = antigravity_db(&real_a, "twin");
        let db_b = antigravity_db(&real_b, "twin");
        symlink(&real_a, &link).unwrap();

        let key = SessionKey {
            agent: Agent::Antigravity,
            id: "twin".into(),
        };
        let policy = list(&[], &[&db_b]);
        let canon_roots = [antigravity_roots(&real_a)];
        let link_roots = [antigravity_roots(&link)];
        let link_db = link.join("conversations/twin.db");

        let canon_matcher = MultiMatcher::cached(&policy, &canon_roots, Path::new("/"));
        assert!(
            canon_matcher
                .matching(&key, std::slice::from_ref(&db_a))
                .is_empty()
        );
        let canon_cache = canon_matcher.cache().unwrap();
        assert!(!canon_cache.matches_scope(&policy, &link_roots, &base));
        assert!(MultiMatcher::try_with_cache(&policy, &link_roots, &base, &canon_cache).is_none());

        let link_matcher = MultiMatcher::cached(&policy, &link_roots, &base);
        assert!(
            link_matcher
                .matching(&key, std::slice::from_ref(&link_db))
                .is_empty()
        );
        let link_cache = link_matcher.cache().unwrap();
        assert!(link_cache.matches_scope(&policy, &link_roots, &base));
        assert!(MultiMatcher::try_with_cache(&policy, &link_roots, &base, &link_cache).is_some());
        assert!(!link_cache.matches_scope(&policy, &canon_roots, Path::new("/")));
        assert!(
            MultiMatcher::try_with_cache(&policy, &canon_roots, Path::new("/"), &link_cache)
                .is_none()
        );

        fs::remove_file(&link).unwrap();
        symlink(&real_b, &link).unwrap();

        assert!(!link_cache.matches_scope(&policy, &link_roots, &base));
        assert!(MultiMatcher::try_with_cache(&policy, &link_roots, &base, &link_cache).is_none());
        let after_flip = MultiMatcher::with_cache(&policy, &link_roots, &base, &link_cache);
        assert!(after_flip.cache().is_none());
        assert_eq!(after_flip.matching(&key, &[link_db]), policy);
    }

    #[test]
    fn antigravity_store_resolves_symlinked_roots_and_rejects_flips_and_archives() {
        let dir = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(dir.path()).unwrap();
        let real_a = base.join("real-a");
        let real_b = base.join("real-b");
        let other = base.join("other");
        let archive = base.join("archive");
        let link_a = base.join("link-a");
        let link_b = base.join("link-b");
        let dir_link = base.join("dir-link");
        let _ = antigravity_db(&real_a, "twin");
        let _ = antigravity_db(&real_b, "twin");
        let _ = antigravity_db(&other, "twin");
        let arch_db = antigravity_db(&archive, "twin");
        symlink(&real_a, &link_a).unwrap();
        symlink(&real_b, &link_b).unwrap();
        symlink(&base, &dir_link).unwrap();

        let canon_roots = [antigravity_roots(&real_a), antigravity_roots(&real_b)];
        let link_roots = [antigravity_roots(&link_a), antigravity_roots(&link_b)];
        let empty = Exclusions::default();
        let canon = MultiMatcher::new(&empty, &canon_roots, Path::new("/"));
        let lexical = MultiMatcher::new(&empty, &link_roots, &base);
        let relative = MultiMatcher::new(
            &empty,
            &[
                antigravity_roots(Path::new("link-a")),
                antigravity_roots(&real_b),
            ],
            &base,
        );
        let dotdot = MultiMatcher::new(
            &empty,
            &[
                antigravity_roots(&base.join("real-a/../link-a")),
                antigravity_roots(&real_b),
            ],
            &base,
        );
        let parent_sym = MultiMatcher::new(
            &empty,
            &[
                antigravity_roots(&dir_link.join("link-a")),
                antigravity_roots(&real_b),
            ],
            &base,
        );

        let first_link_db = link_a.join("conversations/twin.db");
        let second_link_db = link_b.join("conversations/twin.db");
        assert_eq!(
            canon.antigravity_store(&first_link_db),
            Some(real_a.as_path())
        );
        assert_eq!(
            canon.antigravity_store(&second_link_db),
            Some(real_b.as_path())
        );
        assert_eq!(canon.antigravity_store(&arch_db), None);
        assert_eq!(
            lexical.antigravity_store(&first_link_db),
            Some(link_a.as_path())
        );
        assert_eq!(
            lexical.antigravity_store(&real_a.join("conversations/twin.db")),
            Some(link_a.as_path())
        );
        assert_eq!(lexical.antigravity_store(&arch_db), None);

        fs::remove_file(&link_a).unwrap();
        symlink(&other, &link_a).unwrap();
        assert_eq!(canon.antigravity_store(&first_link_db), None);
        assert_eq!(lexical.antigravity_store(&first_link_db), None);

        fs::remove_file(&link_a).unwrap();
        symlink(&real_b, &link_a).unwrap();
        assert_eq!(
            canon.antigravity_store(&first_link_db),
            Some(real_b.as_path())
        );
        assert_eq!(lexical.antigravity_store(&first_link_db), None);
        assert_eq!(relative.antigravity_store(&first_link_db), None);
        assert_eq!(dotdot.antigravity_store(&first_link_db), None);
        assert_eq!(parent_sym.antigravity_store(&first_link_db), None);
        assert_eq!(
            lexical.antigravity_store(Path::new("link-a/conversations/twin.db")),
            None
        );

        fs::remove_dir_all(real_a.join("conversations")).unwrap();
        symlink(other.join("conversations"), real_a.join("conversations")).unwrap();
        assert_eq!(
            canon.antigravity_store(&real_a.join("conversations/twin.db")),
            None
        );
    }

    #[test]
    fn antigravity_store_ranks_matched_prefix_depth_on_nested_flip() {
        let dir = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(dir.path()).unwrap();
        let outer_real = base.join("outer-real");
        let deep_b = base.join("deep-a/b");
        let deep_c = deep_b.join("c");
        let inner_dir = outer_real.join("inner");
        let other_inner = outer_real.join("other");
        let _ = antigravity_db(&inner_dir, "nested");
        let _ = antigravity_db(&other_inner, "nested");
        fs::create_dir_all(&deep_b).unwrap();
        symlink(&base, &deep_c).unwrap();
        let empty = Exclusions::default();
        let nested_matcher = MultiMatcher::new(
            &empty,
            &[
                antigravity_roots(&deep_c.join("outer-real")),
                antigravity_roots(&inner_dir),
            ],
            &base,
        );
        let nested_db = inner_dir.join("conversations/nested.db");
        assert_eq!(
            nested_matcher.antigravity_store(&nested_db),
            Some(inner_dir.as_path())
        );
        fs::remove_dir_all(&inner_dir).unwrap();
        symlink(&other_inner, &inner_dir).unwrap();
        assert_eq!(nested_matcher.antigravity_store(&nested_db), None);
    }

    #[test]
    fn antigravity_store_distinguishes_two_symlinked_stores_with_same_id() {
        let dir = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(dir.path()).unwrap();
        let real_a = base.join("real-a");
        let real_b = base.join("real-b");
        let archive = base.join("archive");
        let link_a = base.join("link-a");
        let link_b = base.join("link-b");
        let db_a = antigravity_db(&real_a, "twin");
        let _ = antigravity_db(&real_b, "twin");
        let arch_db = antigravity_db(&archive, "twin");
        symlink(&real_a, &link_a).unwrap();
        symlink(&real_b, &link_b).unwrap();

        let policy = list(&[], &[&db_a]);
        let canon_roots = [antigravity_roots(&real_a), antigravity_roots(&real_b)];
        let link_roots = [antigravity_roots(&link_a), antigravity_roots(&link_b)];
        let key = SessionKey {
            agent: Agent::Antigravity,
            id: "twin".into(),
        };

        for matcher in [
            MultiMatcher::new(&policy, &canon_roots, Path::new("/")),
            MultiMatcher::new(&policy, &link_roots, &base),
        ] {
            assert_eq!(
                matcher.matching_beside(&link_a.join("conversations/twin.db"), &key),
                policy
            );
            assert!(
                matcher
                    .matching_beside(&link_b.join("conversations/twin.db"), &key)
                    .is_empty()
            );
            assert_eq!(matcher.matching_beside(&arch_db, &key), policy);
        }
    }

    #[test]
    fn store_resolver_catches_leaf_symlinks_and_trailing_slashes() {
        let dir = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(dir.path()).unwrap();
        let real = base.join("real");
        let outside = base.join("outside");
        let link = base.join("link");
        let db = antigravity_db(&real, "ok");
        let outside_db = antigravity_db(&outside, "escaped");
        let leaf_link = real.join("conversations/escaped.db");
        symlink(&outside_db, &leaf_link).unwrap();
        let dir_link = real.join("conversations/sub");
        symlink(&outside, &dir_link).unwrap();
        symlink(&real, &link).unwrap();

        let empty = Exclusions::default();
        let matcher = MultiMatcher::new(&empty, &[antigravity_roots(&real)], Path::new("/"));
        let mut resolver = StoreResolver::default();
        let link_ok = link.join("conversations/ok.db");
        let missing = link.join("conversations/missing.db");
        let trailing = PathBuf::from(format!("{}/", dir_link.display()));

        assert_eq!(
            resolver.resolve_in(&matcher, "ns", &link_ok),
            Some(real.as_path())
        );
        assert_eq!(
            resolver.resolve_in(&matcher, "ns", &db),
            Some(real.as_path())
        );
        assert_eq!(
            resolver.resolve_in(&matcher, "ns", &missing),
            Some(real.as_path())
        );
        assert_eq!(resolver.resolve_in(&matcher, "ns", &leaf_link), None);
        assert_eq!(resolver.resolve_in(&matcher, "ns", &trailing), None);
    }
}
