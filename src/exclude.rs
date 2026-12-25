use crate::{
    Agent, Diagnostic, Error, Result, Roots, SessionKey,
    model::SourceRoot,
    paths::source_identity,
    sources::{cursor, valid_id},
};
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    rc::Rc,
};

const VERSION: u32 = 1;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Stored")]
pub struct Exclusions {
    sessions: BTreeSet<SessionKey>,
    paths: BTreeSet<PathBuf>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Stored {
    sessions: BTreeSet<SessionKey>,
    paths: BTreeSet<PathBuf>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct List {
    version: u32,
    sessions: Vec<String>,
    paths: Vec<PathBuf>,
}

fn devin_parent(key: &SessionKey) -> Option<SessionKey> {
    let (parent, _) = key
        .id
        .split_once('/')
        .filter(|_| key.agent == Agent::Devin)?;
    Some(SessionKey {
        agent: key.agent,
        id: parent.into(),
    })
}

fn check_id(key: &SessionKey) -> Result<()> {
    let valid = match key.id.split_once('/') {
        Some((parent, agent)) => key.agent == Agent::Devin && valid_id(parent) && valid_id(agent),
        None => valid_id(&key.id),
    };
    if !valid {
        return Err(Error::InvalidArgument(format!(
            "invalid session: {:?}",
            key.reference()
        )));
    }
    Ok(())
}

fn check_path(path: &Path) -> Result<()> {
    if path.is_absolute() {
        return Ok(());
    }
    Err(Error::InvalidArgument(format!(
        "path is not absolute: {}",
        path.display()
    )))
}

impl TryFrom<Stored> for Exclusions {
    type Error = Error;

    fn try_from(Stored { sessions, paths }: Stored) -> Result<Self> {
        sessions.iter().try_for_each(check_id)?;
        paths.iter().try_for_each(|path| check_path(path))?;
        Ok(Self { sessions, paths })
    }
}

impl Exclusions {
    pub fn new(
        sessions: BTreeSet<SessionKey>,
        paths: impl IntoIterator<Item = PathBuf>,
    ) -> Result<Self> {
        sessions.iter().try_for_each(check_id)?;
        let paths = paths
            .into_iter()
            .map(|path| {
                check_path(&path)?;
                source_identity(&path, Path::new("/"))
            })
            .collect::<Result<_>>()?;
        Ok(Self { sessions, paths })
    }

    pub fn parse(bytes: &[u8]) -> Result<Self> {
        let invalid = Error::InvalidArgument;
        // serde also reads a struct from an array, which the format does not allow.
        if bytes.iter().find(|byte| !byte.is_ascii_whitespace()) != Some(&b'{') {
            return Err(invalid("not a JSON object".into()));
        }
        let list: List = serde_json::from_slice(bytes).map_err(|e| invalid(e.to_string()))?;
        if list.version != VERSION {
            return Err(invalid(format!("unsupported version {}", list.version)));
        }
        let sessions = list
            .sessions
            .iter()
            .map(|session| {
                session
                    .parse()
                    .map_err(|_| invalid(format!("invalid session: {session:?}")))
            })
            .collect::<Result<_>>()?;
        Self::new(sessions, list.paths)
    }

    pub fn load(path: &Path) -> Result<Self> {
        fs::read(path)
            .map_err(|error| error.to_string())
            .and_then(|bytes| {
                Self::parse(&bytes).map_err(|error| match error {
                    Error::InvalidArgument(reason) => reason,
                    other => other.to_string(),
                })
            })
            .map_err(|reason| {
                Error::InvalidArgument(format!("invalid exclude file {}: {reason}", path.display()))
            })
    }

    #[must_use]
    pub fn union(mut self, other: Self) -> Self {
        self.sessions.extend(other.sessions);
        self.paths.extend(other.paths);
        self
    }

    pub fn is_empty(&self) -> bool {
        self.sessions.is_empty() && self.paths.is_empty()
    }

    /// Whether the list names this session, or the Devin session whose rows hold it.
    pub fn lists(&self, key: &SessionKey) -> bool {
        self.sessions.contains(key)
            || devin_parent(key).is_some_and(|parent| self.sessions.contains(&parent))
    }

    pub(crate) fn check(&self, key: &SessionKey) -> Result<()> {
        if self.lists(key) {
            return Err(Error::InvalidArgument(format!(
                "session {} is on the exclusion list",
                key.reference()
            )));
        }
        Ok(())
    }

    fn extend(&mut self, other: &Self) {
        self.sessions.extend(other.sessions.iter().cloned());
        self.paths.extend(other.paths.iter().cloned());
    }

    pub(crate) fn without(self, other: &Self) -> Self {
        Self {
            sessions: &self.sessions - &other.sessions,
            paths: &self.paths - &other.paths,
        }
    }

    pub(crate) fn entries(&self) -> Vec<String> {
        self.sessions
            .iter()
            .map(SessionKey::reference)
            .chain(self.paths.iter().map(|path| path.display().to_string()))
            .collect()
    }

    pub(crate) fn mentioned_in(&self, text: &str) -> bool {
        self.sessions.iter().any(|key| text.contains(&key.id))
            || self
                .paths
                .iter()
                .any(|path| text.contains(&*path.to_string_lossy()))
    }

    pub(crate) fn covers(&self, other: &Self) -> bool {
        self.sessions.is_superset(&other.sessions) && self.paths.is_superset(&other.paths)
    }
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

/// What a run met of its list, for telling which entries matched nothing.
#[derive(Debug, Default)]
pub struct Matches {
    entries: Exclusions,
    folders: bool,
    agents: BTreeSet<Agent>,
}

impl Matches {
    pub(crate) fn add(&mut self, other: &Self) {
        self.entries.extend(&other.entries);
        self.folders |= other.folders;
        self.agents.extend(&other.agents);
    }

    pub(crate) fn add_entries(&mut self, entries: &Exclusions) {
        self.entries.extend(entries);
    }

    pub(crate) fn add_store(&mut self, agent: Agent) {
        self.agents.insert(agent);
    }

    /// Names the entries that matched nothing in the stores this run looked through.
    pub(crate) fn describe(&self, left_out: bool, ctx: &crate::Context) -> Option<String> {
        let rest = ctx.exclusions.clone().without(&self.entries);
        let matched = Guard::new(&self.entries, &ctx.roots, &ctx.cwd);
        let sessions: Vec<_> = rest
            .sessions
            .iter()
            .filter(|key| self.agents.contains(&key.agent))
            .map(SessionKey::reference)
            .collect();
        let paths: Vec<_> = rest
            .paths
            .iter()
            .filter(|path| self.looked_for(path, ctx))
            .filter(|path| !(matched.hidden(path) && fs::symlink_metadata(path).is_ok()))
            .map(|path| path.display().to_string())
            .collect();
        // A folder that was left out was not listed, so it may hold the file of a listed ID.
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

    /// Whether no store that this run passed over could hold the path.
    fn looked_for(&self, path: &Path, ctx: &crate::Context) -> bool {
        !self.agents.is_empty()
            && !Agent::ALL
                .iter()
                .filter(|agent| !self.agents.contains(agent))
                .flat_map(|agent| stores(&ctx.roots, *agent))
                .filter_map(|store| source_identity(store, &ctx.cwd).ok())
                .any(|store| path.starts_with(store))
    }
}

fn stores(roots: &Roots, agent: Agent) -> Vec<&Path> {
    let archive = roots.archive.as_deref();
    let stores: [Option<&Path>; 4] = match agent {
        Agent::Antigravity => [Some(&roots.antigravity_data), None, None, None],
        Agent::Claude => [Some(&roots.claude_projects), archive, None, None],
        Agent::Codex => [
            Some(&roots.codex_sessions),
            Some(&roots.codex_archived_sessions),
            roots.codex_session_index.parent(),
            archive,
        ],
        Agent::Cursor => [
            Some(&roots.cursor_projects),
            Some(&roots.cursor_chats),
            archive,
            None,
        ],
        Agent::Devin => [roots.devin_sessions_db.parent(), None, None, None],
        Agent::Droid => [Some(&roots.droid_sessions), archive, None, None],
        Agent::Opencode => [roots.opencode_db.parent(), None, None, None],
        Agent::Pi => [Some(&roots.pi_sessions), archive, None, None],
    };
    stores.into_iter().flatten().collect()
}

struct Folder {
    resolved: PathBuf,
    names: Option<Vec<String>>,
    hidden: bool,
}

pub(crate) struct Guard {
    exclusions: Exclusions,
    ids: Option<Regex>,
    cwd: PathBuf,
    roots: BTreeSet<PathBuf>,
    chats: PathBuf,
    folders: RefCell<BTreeMap<PathBuf, Rc<Folder>>>,
    met: RefCell<Matches>,
}

fn pattern(sessions: &BTreeSet<SessionKey>) -> Option<Regex> {
    let ids: Vec<_> = sessions.iter().map(|key| regex::escape(&key.id)).collect();
    RegexBuilder::new(&ids.join("|"))
        .size_limit(1 << 28)
        .build()
        .ok()
        .filter(|_| !ids.is_empty())
}

impl Guard {
    pub(crate) fn new(exclusions: &Exclusions, roots: &Roots, cwd: &Path) -> Self {
        let chats = cwd.join(&roots.cursor_chats);
        let roots = if exclusions.is_empty() {
            BTreeSet::new()
        } else {
            roots
                .source_roots()
                .into_iter()
                .filter_map(|root| match root {
                    SourceRoot::Directory(path) => Some(cwd.join(path)),
                    SourceRoot::ParentDirectory(_) | SourceRoot::FileWithSidecars(_) => None,
                })
                .flat_map(|root| [source_identity(&root, cwd).ok(), Some(root)])
                .flatten()
                .collect()
        };
        Self {
            ids: pattern(&exclusions.sessions),
            exclusions: exclusions.clone(),
            cwd: cwd.into(),
            roots,
            chats,
            folders: RefCell::default(),
            met: RefCell::default(),
        }
    }

    pub(crate) fn of(ctx: &crate::Context) -> Self {
        Self::new(&ctx.exclusions, &ctx.roots, &ctx.cwd)
    }

    pub(crate) const fn exclusions(&self) -> &Exclusions {
        &self.exclusions
    }

    pub(crate) fn lists(&self, key: &SessionKey) -> bool {
        let listed = self.exclusions.lists(key);
        if listed {
            self.meet(&self.naming(key));
        }
        listed
    }

    fn naming(&self, key: &SessionKey) -> Exclusions {
        let parent = devin_parent(key);
        Exclusions {
            sessions: [Some(key), parent.as_ref()]
                .into_iter()
                .flatten()
                .filter(|key| self.exclusions.sessions.contains(key))
                .cloned()
                .collect(),
            paths: BTreeSet::new(),
        }
    }

    fn meet(&self, entries: &Exclusions) {
        self.met.borrow_mut().add_entries(entries);
    }

    /// Takes the list entries that this guard has answered for.
    pub(crate) fn met(&self) -> Matches {
        self.met.take()
    }

    pub(crate) fn lists_id(&self, agent: Agent, id: &str) -> bool {
        self.lists(&SessionKey {
            agent,
            id: id.into(),
        })
    }

    pub(crate) fn lists_subagent_of(&self, devin: &str) -> bool {
        self.exclusions
            .sessions
            .iter()
            .filter_map(devin_parent)
            .any(|parent| parent.id == devin)
    }

    pub(crate) fn excludes(&self, key: &SessionKey, dependencies: &[PathBuf]) -> bool {
        let excluded = self.exclusions.lists(key)
            || dependencies.iter().any(|path| self.hidden(path))
            || !self.exclusions.paths.is_empty() && {
                let chats = chats(key, dependencies);
                self.exclusions
                    .paths
                    .iter()
                    .any(|listed| self.holds_chat(listed, &chats))
            };
        if excluded {
            self.meet(&self.matching(key, dependencies));
        }
        excluded
    }

    /// A row can predate the chat's folder, so its dependencies need not name it.
    fn holds_chat(&self, listed: &Path, chats: &[String]) -> bool {
        !chats.is_empty()
            && listed.starts_with(&self.folder(&self.chats).resolved)
            && chats.iter().any(|id| {
                listed.ends_with(id)
                    || listed.parent().is_some_and(|chat| chat.ends_with(id))
                    || fs::symlink_metadata(listed.join(id)).is_ok()
            })
    }

    /// The list entries for which `excludes` is true.
    pub(crate) fn matching(&self, key: &SessionKey, dependencies: &[PathBuf]) -> Exclusions {
        let chats = chats(key, dependencies);
        let mut matching = self.hiding(dependencies);
        matching.extend(&self.naming(key));
        matching.paths.extend(
            self.exclusions
                .paths
                .iter()
                .filter(|listed| self.holds_chat(listed, &chats))
                .cloned(),
        );
        matching
    }

    /// The list entries for which `hides` is true for one of the paths.
    fn hiding(&self, hidden: &[PathBuf]) -> Exclusions {
        let mut names = Vec::new();
        let mut paths = Vec::new();
        for path in hidden {
            let path = self.cwd.join(path);
            let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
                continue;
            };
            let folder = self.folder(parent);
            if let Some(above) = &folder.names {
                names.extend(above.iter().cloned());
                names.push(name.to_string_lossy().into_owned());
            }
            let resolved = folder.resolved.join(name);
            paths.extend(twin(&resolved));
            paths.push(resolved);
        }
        Exclusions {
            sessions: self
                .exclusions
                .sessions
                .iter()
                .filter(|session| names.iter().any(|name| name.contains(&session.id)))
                .cloned()
                .collect(),
            paths: self
                .exclusions
                .paths
                .iter()
                .filter(|listed| paths.iter().any(|path| path.starts_with(listed)))
                .cloned()
                .collect(),
        }
    }

    pub(crate) fn hides(&self, path: &Path) -> bool {
        let hidden = self.hidden(path);
        if hidden {
            self.meet(&self.hiding(&[path.to_owned()]));
            let folder = fs::symlink_metadata(self.cwd.join(path)).is_ok_and(|meta| meta.is_dir());
            self.met.borrow_mut().folders |= folder;
        }
        hidden
    }

    fn hidden(&self, path: &Path) -> bool {
        if self.exclusions.is_empty() {
            return false;
        }
        let path = self.cwd.join(path);
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return self.folder(&path).hidden;
        };
        let folder = self.folder(parent);
        let resolved = folder.resolved.join(name);
        folder.hidden
            || folder.names.is_some() && self.names(&name.to_string_lossy())
            || self.exclusions.paths.contains(&resolved)
            || twin(&resolved).is_some_and(|twin| self.exclusions.paths.contains(&twin))
    }

    pub(crate) fn hides_any<'a>(&self, paths: impl IntoIterator<Item = &'a PathBuf>) -> bool {
        paths
            .into_iter()
            .fold(false, |hidden, path| self.hides(path) | hidden)
    }

    /// The IDs of `agent` as a JSON array for `json_each`.
    pub(crate) fn ids(&self, agent: Agent) -> String {
        let ids: Vec<_> = self
            .exclusions
            .sessions
            .iter()
            .filter(|key| key.agent == agent)
            .map(|key| key.id.as_str())
            .collect();
        serde_json::json!(ids).to_string()
    }

    fn names(&self, name: &str) -> bool {
        self.ids.as_ref().map_or_else(
            || {
                self.exclusions
                    .sessions
                    .iter()
                    .any(|key| name.contains(&key.id))
            },
            |ids| ids.is_match(name),
        )
    }

    fn folder(&self, path: &Path) -> Rc<Folder> {
        if let Some(known) = self.folders.borrow().get(path) {
            return Rc::clone(known);
        }
        let resolved = match (path.parent(), path.file_name()) {
            (Some(parent), Some(name)) => {
                let joined = self.folder(parent).resolved.join(name);
                fs::canonicalize(&joined).unwrap_or(joined)
            }
            _ => source_identity(path, &self.cwd).unwrap_or_else(|_| path.into()),
        };
        let below: Vec<_> = [path, &resolved]
            .into_iter()
            .flat_map(|path| {
                self.roots
                    .iter()
                    .filter_map(|root| path.strip_prefix(root).ok())
            })
            .collect();
        let names = (!below.is_empty()).then(|| {
            below
                .into_iter()
                .flat_map(Path::iter)
                .map(|name| name.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        });
        let folder = Rc::new(Folder {
            hidden: names.iter().flatten().any(|name| self.names(name))
                || resolved
                    .ancestors()
                    .any(|folder| self.exclusions.paths.contains(folder)),
            names,
            resolved,
        });
        self.folders
            .borrow_mut()
            .insert(path.into(), Rc::clone(&folder));
        folder
    }
}

fn chats(key: &SessionKey, dependencies: &[PathBuf]) -> Vec<String> {
    if key.agent != Agent::Cursor {
        return Vec::new();
    }
    dependencies
        .first()
        .and_then(|transcript| cursor::parent(transcript))
        .into_iter()
        .chain([key.id.clone()])
        .collect()
}

/// Codex replaces an idle `<name>.jsonl` with `<name>.jsonl.zst` and back.
fn twin(path: &Path) -> Option<PathBuf> {
    let name = path.file_name()?.to_str()?;
    let twin = name.strip_suffix(".jsonl.zst").map_or_else(
        || {
            name.strip_suffix(".jsonl")
                .map(|stem| format!("{stem}.jsonl.zst"))
        },
        |stem| Some(format!("{stem}.jsonl")),
    )?;
    Some(path.with_file_name(twin))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::context;
    use std::os::unix::fs::symlink;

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
            ("{\"version\": 1", "EOF"),
            (
                r#"{"version": 1, "sessions": [], "paths": []} x"#,
                "trailing",
            ),
            (r#"{"sessions": [], "paths": []}"#, "missing field"),
            (r#"{"version": 1, "paths": []}"#, "missing field"),
            (r#"{"version": 1, "sessions": []}"#, "missing field"),
            (
                r#"{"version": 1, "sessions": [], "paths": [], "note": 1}"#,
                "unknown field",
            ),
            (
                r#"{"version": 1, "version": 1, "sessions": [], "paths": []}"#,
                "duplicate field",
            ),
            (
                r#"{"version": 2, "sessions": [], "paths": []}"#,
                "unsupported version 2",
            ),
            (
                r#"{"version": "1", "sessions": [], "paths": []}"#,
                "invalid type",
            ),
            (
                r#"{"version": 1, "sessions": null, "paths": []}"#,
                "invalid type",
            ),
            (
                r#"{"version": 1, "sessions": ["other:one"], "paths": []}"#,
                "invalid session: \"other:one\"",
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
        let guard = Guard::new(&list(&["claude:abc-1"], &[]), &ctx.roots, &ctx.cwd);
        let archive = ctx.roots.archive.as_ref().unwrap();
        for hidden in [
            ctx.roots.claude_projects.join("app/abc-1.jsonl"),
            ctx.roots
                .claude_projects
                .join("app/abc-1/subagents/agent-2.jsonl"),
            archive.join("label/2026_abc-1.jsonl"),
            ctx.roots.codex_sessions.join("rollout-abc-1.jsonl.zst"),
        ] {
            assert!(guard.hides(&hidden), "{}", hidden.display());
        }
        for shown in [
            ctx.roots.claude_projects.clone(),
            ctx.roots.claude_projects.join("app/abc-2.jsonl"),
            ctx.roots.devin_sessions_db.clone(),
        ] {
            assert!(!guard.hides(&shown), "{}", shown.display());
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
                let guard = Guard::new(&list(&[], &[&listed.join(spelled)]), &ctx.roots, &ctx.cwd);
                assert!(guard.hides(&seen.join("project")));
                assert!(guard.hides(&seen.join("project/deep/one.jsonl")));
                assert!(!guard.hides(&seen.join("project-two/one.jsonl")));
                assert!(!guard.hides(seen));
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
        let guard = Guard::new(&all, &ctx.roots, &ctx.cwd);
        let entries: Vec<_> = all
            .sessions
            .iter()
            .map(|session| Exclusions {
                sessions: [session.clone()].into(),
                ..Exclusions::default()
            })
            .chain(all.paths.iter().map(|path| Exclusions {
                paths: [path.clone()].into(),
                ..Exclusions::default()
            }))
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
                    Guard::new(entry, &ctx.roots, &ctx.cwd).excludes(&key, &dependencies),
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
        let guard = Guard::new(&list(&[], &[&gone]), &ctx.roots, &ctx.cwd);
        assert!(guard.hides(&gone));
    }

    #[test]
    fn a_rollout_and_its_compressed_copy_are_one_path() {
        let ctx = context(Path::new("/fixture"));
        let plain = ctx.roots.codex_sessions.join("one.jsonl");
        let compressed = ctx.roots.codex_sessions.join("one.jsonl.zst");
        for listed in [&plain, &compressed] {
            let guard = Guard::new(&list(&[], &[listed]), &ctx.roots, &ctx.cwd);
            assert!(guard.hides(&plain) && guard.hides(&compressed));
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
}
