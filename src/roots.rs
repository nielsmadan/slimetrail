use crate::{
    Agent, Error, Result, Roots,
    config::{CodexStore, Stores},
    model::{Context, SourceRoot},
    paths::{ProbedPath, probe_path},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

const DISABLED_CODEX_TITLE_INDEX: &str =
    "/.slimetrail-disabled-codex-title-index/session_index.jsonl";
const DISABLED_CURSOR_CHATS: &str = "/.slimetrail-disabled-cursor-chats";

pub fn resolve_roots(home: &Path, env: &BTreeMap<String, String>) -> Result<Roots> {
    let mut vars = env.clone();
    vars.remove("ANTIGRAVITY_APP_DATA_DIR");
    if let Some(value) = vars.remove("ANTIGRAVITY_DATA_DIR") {
        vars.insert("ANTIGRAVITY_APP_DATA_DIR".into(), value);
    }
    Ok(slugline::resolve_roots(home, &vars)?)
}

const fn agent_uses_archive(agent: Agent) -> bool {
    matches!(
        agent,
        Agent::Antigravity
            | Agent::Claude
            | Agent::Codex
            | Agent::Cursor
            | Agent::Droid
            | Agent::Pi
    )
}

const fn stores_configure(stores: &Stores, agent: Agent) -> bool {
    stores.has_agent_stores(agent) || (agent_uses_archive(agent) && !stores.archive.is_empty())
}

pub(crate) fn safe_matcher_root(root: &Roots) -> Roots {
    if root.cursor_chats.as_os_str().is_empty() {
        Roots {
            cursor_chats: PathBuf::from(DISABLED_CURSOR_CHATS),
            ..root.clone()
        }
    } else {
        root.clone()
    }
}

fn root_path_identity(path: &Path, cwd: &Path) -> Result<PathBuf> {
    if path.as_os_str().is_empty()
        || path == Path::new(DISABLED_CURSOR_CHATS)
        || path == Path::new(DISABLED_CODEX_TITLE_INDEX)
    {
        Ok(path.to_path_buf())
    } else {
        crate::paths::source_identity(path, cwd)
    }
}

pub(crate) fn matcher_root_identity(root: &Roots, cwd: &Path) -> Result<Roots> {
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
    Ok(Roots {
        claude_projects: root_path_identity(claude_projects, cwd)?,
        codex_sessions: root_path_identity(codex_sessions, cwd)?,
        codex_archived_sessions: root_path_identity(codex_archived_sessions, cwd)?,
        codex_session_index: root_path_identity(codex_session_index, cwd)?,
        cursor_projects: root_path_identity(cursor_projects, cwd)?,
        cursor_chats: root_path_identity(cursor_chats, cwd)?,
        devin_sessions_db: root_path_identity(devin_sessions_db, cwd)?,
        droid_sessions: root_path_identity(droid_sessions, cwd)?,
        opencode_db: root_path_identity(opencode_db, cwd)?,
        opencode_legacy_storage: root_path_identity(opencode_legacy_storage, cwd)?,
        pi_sessions: root_path_identity(pi_sessions, cwd)?,
        archive: archive
            .as_deref()
            .map(|path| root_path_identity(path, cwd))
            .transpose()?,
        antigravity_data: root_path_identity(antigravity_data, cwd)?,
    })
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) struct CodexRoot {
    sessions: PathBuf,
    archived_sessions: PathBuf,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    extra_archived_sessions: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    session_index: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) struct CursorRoot {
    projects: PathBuf,
    chats: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) struct OpencodeRoot {
    db: PathBuf,
    legacy_storage: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "agent", rename_all = "snake_case")]
pub(crate) enum AgentRoots {
    Antigravity {
        stores: Vec<PathBuf>,
        archives: Vec<PathBuf>,
    },
    Claude {
        stores: Vec<PathBuf>,
        archives: Vec<PathBuf>,
    },
    Codex {
        stores: Vec<CodexRoot>,
        archives: Vec<PathBuf>,
    },
    Cursor {
        stores: Vec<CursorRoot>,
        archives: Vec<PathBuf>,
    },
    Devin {
        stores: Vec<PathBuf>,
    },
    Droid {
        stores: Vec<PathBuf>,
        archives: Vec<PathBuf>,
    },
    Opencode {
        stores: Vec<OpencodeRoot>,
    },
    Pi {
        stores: Vec<PathBuf>,
        archives: Vec<PathBuf>,
    },
}

fn matcher_roots_with_archives<T>(
    stores: &[T],
    archives: &[PathBuf],
    assign: impl Fn(&mut Roots, &T),
) -> Vec<Roots> {
    stores
        .iter()
        .enumerate()
        .map(|(i, store)| {
            let mut roots = empty_roots();
            assign(&mut roots, store);
            roots.archive = archives.get(i).cloned();
            roots
        })
        .chain(archives.iter().skip(stores.len()).map(|archive| Roots {
            archive: Some(archive.clone()),
            ..empty_roots()
        }))
        .collect()
}

impl AgentRoots {
    pub(crate) fn to_matcher_roots(&self) -> Vec<Roots> {
        match self {
            Self::Antigravity { stores, archives } => {
                matcher_roots_with_archives(stores, archives, |roots, store| {
                    roots.antigravity_data.clone_from(store);
                })
            }
            Self::Claude { stores, archives } => {
                matcher_roots_with_archives(stores, archives, |roots, store| {
                    roots.claude_projects.clone_from(store);
                })
            }
            Self::Codex { stores, archives } => {
                let mut out = matcher_roots_with_archives(stores, archives, |roots, store| {
                    roots.codex_sessions.clone_from(&store.sessions);
                    roots
                        .codex_archived_sessions
                        .clone_from(&store.archived_sessions);
                    roots.codex_session_index = store
                        .session_index
                        .clone()
                        .unwrap_or_else(|| PathBuf::from(DISABLED_CODEX_TITLE_INDEX));
                });
                out.extend(stores.iter().flat_map(|store| {
                    store.extra_archived_sessions.iter().map(|archived| Roots {
                        codex_archived_sessions: archived.clone(),
                        ..empty_roots()
                    })
                }));
                out
            }
            Self::Cursor { stores, archives } => {
                matcher_roots_with_archives(stores, archives, |roots, store| {
                    roots.cursor_projects.clone_from(&store.projects);
                    roots.cursor_chats.clone_from(&store.chats);
                })
            }
            Self::Devin { stores } => stores
                .iter()
                .map(|store| Roots {
                    devin_sessions_db: store.clone(),
                    ..empty_roots()
                })
                .collect(),
            Self::Droid { stores, archives } => {
                matcher_roots_with_archives(stores, archives, |roots, store| {
                    roots.droid_sessions.clone_from(store);
                })
            }
            Self::Opencode { stores } => stores
                .iter()
                .map(|store| Roots {
                    opencode_db: store.db.clone(),
                    opencode_legacy_storage: store.legacy_storage.clone(),
                    ..empty_roots()
                })
                .collect(),
            Self::Pi { stores, archives } => {
                matcher_roots_with_archives(stores, archives, |roots, store| {
                    roots.pi_sessions.clone_from(store);
                })
            }
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ExplicitStore {
    pub(crate) read: PathBuf,
    pub(crate) id: PathBuf,
    pub(crate) subroots: Vec<PathBuf>,
}

#[derive(Debug, Clone)]
pub(crate) struct ResolvedAgent {
    pub(crate) identity: AgentRoots,
    pub(crate) reader_roots: Vec<Roots>,
    pub(crate) overflow_archives: Vec<PathBuf>,
    pub(crate) extra_codex_archived: Vec<(PathBuf, Option<PathBuf>)>,
    pub(crate) explicit_stores: Vec<ExplicitStore>,
    pub(crate) explicit_archives: Vec<ExplicitStore>,
    pub(crate) archived_prefixes: Vec<PathBuf>,
    protected: Vec<SourceRoot>,
    store_dirs: Vec<PathBuf>,
}

impl ResolvedAgent {
    pub(crate) const fn needs_staging(&self) -> bool {
        !self.overflow_archives.is_empty() || !self.extra_codex_archived.is_empty()
    }

    pub(crate) fn codex_title_index(&self) -> Option<&Path> {
        self.reader_roots.iter().find_map(|roots| {
            let index = &roots.codex_session_index;
            (!index.as_os_str().is_empty() && index != Path::new(DISABLED_CODEX_TITLE_INDEX))
                .then_some(index.as_path())
        })
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct ResolvedStores {
    agents: BTreeMap<Agent, ResolvedAgent>,
    archives: Archives,
}

impl ResolvedStores {
    pub(crate) fn resolve(ctx: &Context) -> Result<Self> {
        ctx.stores.validate()?;
        if ctx.stores.is_empty() {
            return Ok(Self::default());
        }
        let archives = collect_archives(ctx)?;
        let mut agents = BTreeMap::new();
        for agent in Agent::ALL {
            if stores_configure(&ctx.stores, agent) {
                agents.insert(agent, resolve_agent_with_archives(ctx, agent, &archives)?);
            }
        }
        Ok(Self { agents, archives })
    }

    pub(crate) fn agent(&self, agent: Agent) -> Option<&ResolvedAgent> {
        self.agents.get(&agent)
    }

    pub(crate) fn needs_staging(&self, agent: Agent) -> bool {
        self.agent(agent).is_some_and(ResolvedAgent::needs_staging)
    }

    pub(crate) fn single_antigravity_root(&self, ctx: &Context) -> Option<PathBuf> {
        self.agent(Agent::Antigravity).map_or_else(
            || {
                let root = ctx.reader_roots().antigravity_data;
                (!root.as_os_str().is_empty()).then_some(root)
            },
            |resolved| {
                (resolved.reader_roots.len() == 1)
                    .then(|| resolved.reader_roots[0].antigravity_data.clone())
            },
        )
    }

    pub(crate) fn protected_roots(&self, ctx: &Context) -> Vec<SourceRoot> {
        let mut out = Vec::new();
        let mut seen = BTreeSet::new();
        for root in crate::ProtectedRoots::source_roots(&ctx.roots) {
            let key = protected_key(&root);
            if seen.insert(key) {
                out.push(root);
            }
        }
        for resolved in self.agents.values() {
            for root in &resolved.protected {
                let key = protected_key(root);
                if seen.insert(key) {
                    out.push(root.clone());
                }
            }
        }
        for archive in &self.archives.readers {
            let root = SourceRoot::Directory(archive.clone());
            let key = protected_key(&root);
            if seen.insert(key) {
                out.push(root);
            }
        }
        out
    }

    pub(crate) fn matcher_roots(&self, ctx: &Context) -> Vec<Roots> {
        let primary = safe_matcher_root(&ctx.reader_roots());
        if self.agents.is_empty() {
            return vec![primary];
        }
        let mut per_agent: Vec<(Agent, Vec<&Roots>)> = Vec::new();
        for (&agent, resolved) in &self.agents {
            let extras: Vec<&Roots> = resolved
                .reader_roots
                .iter()
                .filter(|roots| !agent_roots_covered_by(&primary, agent, roots))
                .collect();
            if !extras.is_empty() {
                per_agent.push((agent, extras));
            }
        }
        let extra_codex_archived: Vec<&PathBuf> = self
            .agent(Agent::Codex)
            .map(|resolved| {
                resolved
                    .extra_codex_archived
                    .iter()
                    .map(|(archived, _)| archived)
                    .collect()
            })
            .unwrap_or_default();
        let extra_archives: Vec<&PathBuf> = self
            .archives
            .readers
            .iter()
            .filter(|archive| primary.archive.as_ref() != Some(*archive))
            .collect();
        let slots = per_agent
            .iter()
            .map(|(_, list)| list.len())
            .chain([extra_codex_archived.len(), extra_archives.len()])
            .max()
            .unwrap_or(0);
        let mut out = Vec::with_capacity(1 + slots);
        out.push(primary);
        for slot in 0..slots {
            let mut packed = empty_roots();
            for (agent, list) in &per_agent {
                if let Some(roots) = list.get(slot) {
                    copy_agent_fields(&mut packed, *agent, roots);
                }
            }
            if let Some(archived) = extra_codex_archived.get(slot) {
                if packed.codex_archived_sessions.as_os_str().is_empty() {
                    packed.codex_archived_sessions.clone_from(archived);
                } else {
                    out.push(Roots {
                        codex_archived_sessions: (*archived).clone(),
                        ..empty_roots()
                    });
                }
            }
            if let Some(archive) = extra_archives.get(slot) {
                packed.archive = Some((*archive).clone());
            }
            out.push(packed);
        }
        out
    }

    pub(crate) fn store_dirs(&self, ctx: &Context, agent: Agent) -> Vec<PathBuf> {
        let mut dirs = default_store_dirs(&ctx.roots, agent);
        if let Some(resolved) = self.agent(agent) {
            for dir in &resolved.store_dirs {
                if !dirs.contains(dir) {
                    dirs.push(dir.clone());
                }
            }
        }
        dirs
    }
}

fn protected_key(root: &SourceRoot) -> (u8, PathBuf) {
    match root {
        SourceRoot::Directory(path) => (0, path.clone()),
        SourceRoot::ParentDirectory(path) => (1, path.clone()),
        SourceRoot::FileWithSidecars(path) => (2, path.clone()),
    }
}

fn agent_roots_covered_by(primary: &Roots, agent: Agent, roots: &Roots) -> bool {
    match agent {
        Agent::Antigravity => roots.antigravity_data == primary.antigravity_data,
        Agent::Claude => roots.claude_projects == primary.claude_projects,
        Agent::Codex => {
            roots.codex_sessions == primary.codex_sessions
                && roots.codex_archived_sessions == primary.codex_archived_sessions
                && roots.codex_session_index == primary.codex_session_index
        }
        Agent::Cursor => {
            roots.cursor_projects == primary.cursor_projects
                && roots.cursor_chats == primary.cursor_chats
        }
        Agent::Devin => roots.devin_sessions_db == primary.devin_sessions_db,
        Agent::Droid => roots.droid_sessions == primary.droid_sessions,
        Agent::Opencode => {
            roots.opencode_db == primary.opencode_db
                && roots.opencode_legacy_storage == primary.opencode_legacy_storage
        }
        Agent::Pi => roots.pi_sessions == primary.pi_sessions,
        _ => true,
    }
}

fn copy_agent_fields(target: &mut Roots, agent: Agent, source: &Roots) {
    match agent {
        Agent::Antigravity => target.antigravity_data.clone_from(&source.antigravity_data),
        Agent::Claude => target.claude_projects.clone_from(&source.claude_projects),
        Agent::Codex => {
            target.codex_sessions.clone_from(&source.codex_sessions);
            target
                .codex_archived_sessions
                .clone_from(&source.codex_archived_sessions);
            target
                .codex_session_index
                .clone_from(&source.codex_session_index);
        }
        Agent::Cursor => {
            target.cursor_projects.clone_from(&source.cursor_projects);
            target.cursor_chats.clone_from(&source.cursor_chats);
        }
        Agent::Devin => target
            .devin_sessions_db
            .clone_from(&source.devin_sessions_db),
        Agent::Droid => target.droid_sessions.clone_from(&source.droid_sessions),
        Agent::Opencode => {
            target.opencode_db.clone_from(&source.opencode_db);
            target
                .opencode_legacy_storage
                .clone_from(&source.opencode_legacy_storage);
        }
        Agent::Pi => target.pi_sessions.clone_from(&source.pi_sessions),
        _ => {}
    }
}

fn default_store_dirs(roots: &Roots, agent: Agent) -> Vec<PathBuf> {
    let mut dirs = match agent {
        Agent::Antigravity => vec![roots.antigravity_data.clone()],
        Agent::Claude => vec![roots.claude_projects.clone()],
        Agent::Codex => {
            let mut dirs = vec![
                roots.codex_sessions.clone(),
                roots.codex_archived_sessions.clone(),
            ];
            if let Some(parent) = roots.codex_session_index.parent()
                && !parent.as_os_str().is_empty()
            {
                dirs.push(parent.to_path_buf());
            }
            dirs
        }
        Agent::Cursor => vec![roots.cursor_projects.clone(), roots.cursor_chats.clone()],
        Agent::Devin => roots
            .devin_sessions_db
            .parent()
            .map(|parent| vec![parent.to_path_buf()])
            .unwrap_or_default(),
        Agent::Droid => vec![roots.droid_sessions.clone()],
        Agent::Opencode => {
            let mut dirs = vec![roots.opencode_legacy_storage.clone()];
            if let Some(parent) = roots.opencode_db.parent() {
                dirs.push(parent.to_path_buf());
            }
            dirs
        }
        Agent::Pi => vec![roots.pi_sessions.clone()],
        _ => Vec::new(),
    };
    if agent_uses_archive(agent)
        && let Some(archive) = &roots.archive
    {
        dirs.push(archive.clone());
    }
    dirs
}

fn empty_roots() -> Roots {
    Roots {
        antigravity_data: PathBuf::new(),
        claude_projects: PathBuf::new(),
        codex_sessions: PathBuf::new(),
        codex_archived_sessions: PathBuf::new(),
        codex_session_index: PathBuf::from(DISABLED_CODEX_TITLE_INDEX),
        cursor_projects: PathBuf::new(),
        cursor_chats: PathBuf::from(DISABLED_CURSOR_CHATS),
        devin_sessions_db: PathBuf::new(),
        droid_sessions: PathBuf::new(),
        opencode_db: PathBuf::new(),
        opencode_legacy_storage: PathBuf::new(),
        pi_sessions: PathBuf::new(),
        archive: None,
    }
}

pub(crate) fn overflow_roots(
    agent: Agent,
    empty: &Path,
    archive: PathBuf,
    antigravity_hint: Option<&Path>,
    codex_title_index: Option<&Path>,
) -> Roots {
    let mut roots = empty_roots();
    if agent != Agent::Antigravity
        && let Some(agy) = antigravity_hint
    {
        roots.antigravity_data = agy.to_path_buf();
    }
    match agent {
        Agent::Antigravity => roots.antigravity_data = empty.to_path_buf(),
        Agent::Claude => roots.claude_projects = empty.to_path_buf(),
        Agent::Codex => {
            roots.codex_sessions = empty.to_path_buf();
            roots.codex_archived_sessions = empty.to_path_buf();
            roots.codex_session_index = codex_title_index.map_or_else(
                || PathBuf::from(DISABLED_CODEX_TITLE_INDEX),
                Path::to_path_buf,
            );
        }
        Agent::Cursor => {
            roots.cursor_projects = empty.to_path_buf();
            roots.cursor_chats = empty.to_path_buf();
        }
        Agent::Droid => roots.droid_sessions = empty.to_path_buf(),
        Agent::Pi => roots.pi_sessions = empty.to_path_buf(),
        _ => {}
    }
    roots.archive = Some(archive);
    roots
}

pub(crate) fn extra_codex_archived_roots(
    empty: &Path,
    archived_sessions: PathBuf,
    title_index: Option<&Path>,
) -> Roots {
    Roots {
        codex_sessions: empty.to_path_buf(),
        codex_archived_sessions: archived_sessions,
        codex_session_index: title_index.map_or_else(
            || PathBuf::from(DISABLED_CODEX_TITLE_INDEX),
            Path::to_path_buf,
        ),
        ..empty_roots()
    }
}

pub(crate) fn roots_own_archive(roots: &Roots, source: &Path, dependencies: &[PathBuf]) -> bool {
    roots.archive.as_deref().is_some_and(|prefix| {
        !prefix.as_os_str().is_empty()
            && (source.starts_with(prefix)
                || dependencies.iter().any(|dep| dep.starts_with(prefix)))
    })
}

pub(crate) fn roots_own_live(
    roots: &Roots,
    agent: Agent,
    source: &Path,
    dependencies: &[PathBuf],
) -> bool {
    let matches_any = |prefix: &Path| {
        !prefix.as_os_str().is_empty()
            && (source.starts_with(prefix)
                || dependencies.iter().any(|dep| dep.starts_with(prefix)))
    };
    let matches_sqlite = |db: &Path| {
        let prefix = db.to_string_lossy();
        !prefix.is_empty()
            && (source
                .to_string_lossy()
                .strip_prefix(prefix.as_ref())
                .is_some_and(|rest| rest.starts_with("#session="))
                || dependencies.iter().any(|dep| dep == db))
    };
    match agent {
        Agent::Antigravity => matches_any(&roots.antigravity_data),
        Agent::Claude => matches_any(&roots.claude_projects),
        Agent::Codex => {
            matches_any(&roots.codex_sessions) || matches_any(&roots.codex_archived_sessions)
        }
        Agent::Cursor => matches_any(&roots.cursor_projects) || matches_any(&roots.cursor_chats),
        Agent::Devin => matches_sqlite(&roots.devin_sessions_db),
        Agent::Droid => matches_any(&roots.droid_sessions),
        Agent::Opencode => {
            matches_sqlite(&roots.opencode_db) || matches_any(&roots.opencode_legacy_storage)
        }
        Agent::Pi => matches_any(&roots.pi_sessions),
        _ => false,
    }
}

fn dir_str(dir: &Path) -> Result<String> {
    dir.to_str().map(str::to_owned).ok_or_else(|| {
        Error::InvalidArgument(format!("store path is not UTF-8: {}", dir.display()))
    })
}

fn relative_layout(base_roots: &Path, prefix: &Path, dir: &Path) -> Result<PathBuf> {
    let rel = base_roots.strip_prefix(prefix).map_err(|_| {
        Error::InvalidArgument(format!("unexpected store layout for {}", dir.display()))
    })?;
    Ok(dir.join(rel))
}

fn env_map(vars: &[(&str, &str)]) -> BTreeMap<String, String> {
    vars.iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

fn resolve_store_dir(agent: Agent, dir: &Path) -> Result<Roots> {
    let value = dir_str(dir)?;
    let root = Path::new("/");
    let vars = match agent {
        Agent::Antigravity => env_map(&[("ANTIGRAVITY_DATA_DIR", value.as_str())]),
        Agent::Claude => env_map(&[("CLAUDE_CONFIG_DIR", value.as_str())]),
        Agent::Codex => env_map(&[("CODEX_HOME", value.as_str())]),
        Agent::Cursor => {
            let base = resolve_roots(
                root,
                &env_map(&[("CURSOR_DATA_DIR", "/base"), ("CURSOR_CONFIG_DIR", "/base")]),
            )?;
            let mut out = empty_roots();
            out.cursor_projects = relative_layout(&base.cursor_projects, Path::new("/base"), dir)?;
            out.cursor_chats = relative_layout(&base.cursor_chats, Path::new("/base"), dir)?;
            return Ok(out);
        }
        Agent::Devin => env_map(&[("DEVIN_SESSIONS_DIR", value.as_str())]),
        Agent::Droid => {
            let base = resolve_roots(root, &env_map(&[("FACTORY_HOME_OVERRIDE", "/")]))?;
            let mut out = empty_roots();
            out.droid_sessions =
                relative_layout(&base.droid_sessions, Path::new("/.factory"), dir)?;
            return Ok(out);
        }
        Agent::Opencode => {
            let base = resolve_roots(root, &env_map(&[("XDG_DATA_HOME", "/")]))?;
            let mut out = empty_roots();
            out.opencode_db = relative_layout(&base.opencode_db, Path::new("/opencode"), dir)?;
            out.opencode_legacy_storage =
                relative_layout(&base.opencode_legacy_storage, Path::new("/opencode"), dir)?;
            return Ok(out);
        }
        Agent::Pi => env_map(&[("PI_CODING_AGENT_DIR", value.as_str())]),
        _ => {
            return Err(Error::InvalidArgument(format!(
                "unsupported store agent: {agent}"
            )));
        }
    };
    resolve_roots(root, &vars)
}

#[derive(Debug, Clone, Default)]
struct Archives {
    identities: Vec<PathBuf>,
    readers: Vec<PathBuf>,
    explicit: Vec<ExplicitStore>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Origin {
    Default,
    Configured,
}

fn update_reader(existing: &mut PathBuf, existing_symlink: &mut bool, read: &Path, symlink: bool) {
    let replace = match (*existing_symlink, symlink) {
        (true, false) => true,
        (false, true) => false,
        _ => read < existing.as_path(),
    };
    if replace {
        existing.clear();
        existing.push(read);
        *existing_symlink = symlink;
    }
}

fn collect_archives(ctx: &Context) -> Result<Archives> {
    let primary = ctx.reader_roots().archive;
    let configured = &ctx.stores.archive;
    let mut by_id: BTreeMap<PathBuf, (PathBuf, bool)> = BTreeMap::new();
    let mut explicit_ids: BTreeSet<PathBuf> = BTreeSet::new();
    let add = |map: &mut BTreeMap<PathBuf, (PathBuf, bool)>, probed: &ProbedPath| {
        map.entry(probed.id.clone())
            .and_modify(|(existing, symlink)| {
                update_reader(existing, symlink, &probed.read, probed.is_leaf_symlink);
            })
            .or_insert_with(|| (probed.read.clone(), probed.is_leaf_symlink));
    };

    if let Some(archive) = primary {
        let probed = probe_path(&archive, &ctx.cwd)?;
        if probed.exists_or_unreadable {
            add(&mut by_id, &probed);
        }
    }
    for archive in configured {
        let probed = probe_path(archive, &ctx.cwd)?;
        add(&mut by_id, &probed);
        explicit_ids.insert(probed.id);
    }

    let identities = by_id.keys().cloned().collect();
    let explicit = by_id
        .iter()
        .filter(|(id, _)| explicit_ids.contains(*id))
        .map(|(id, (read, _))| ExplicitStore {
            read: read.clone(),
            id: id.clone(),
            subroots: Vec::new(),
        })
        .collect();
    let readers = by_id.into_values().map(|(read, _)| read).collect();
    Ok(Archives {
        identities,
        readers,
        explicit,
    })
}

fn direct_subroots(agent: Agent, dir: &Path, cwd: &Path) -> Result<Vec<PathBuf>> {
    let resolved = resolve_store_dir(agent, dir)?;
    let raw: Vec<PathBuf> = match agent {
        Agent::Claude => vec![resolved.claude_projects],
        Agent::Codex => vec![resolved.codex_sessions, resolved.codex_archived_sessions],
        Agent::Cursor => vec![resolved.cursor_projects, resolved.cursor_chats],
        Agent::Devin => vec![resolved.devin_sessions_db],
        Agent::Droid => vec![resolved.droid_sessions],
        Agent::Opencode => vec![resolved.opencode_db],
        Agent::Pi => vec![resolved.pi_sessions],
        _ => Vec::new(),
    };
    raw.into_iter()
        .map(|path| Ok(probe_path(&path, cwd)?.read))
        .collect()
}

fn collect_explicit_stores<'a>(
    agent: Agent,
    dirs: impl IntoIterator<Item = &'a Path>,
    cwd: &Path,
) -> Result<Vec<ExplicitStore>> {
    let mut by_id: BTreeMap<PathBuf, (PathBuf, bool)> = BTreeMap::new();
    for dir in dirs {
        let probed = probe_path(dir, cwd)?;
        by_id
            .entry(probed.id)
            .and_modify(|(existing, symlink)| {
                update_reader(existing, symlink, &probed.read, probed.is_leaf_symlink);
            })
            .or_insert((probed.read, probed.is_leaf_symlink));
    }
    by_id
        .into_iter()
        .map(|(id, (read, _))| {
            let subroots = direct_subroots(agent, &read, cwd)?;
            Ok(ExplicitStore { read, id, subroots })
        })
        .collect()
}

fn collect_single_path(
    primary_probed: ProbedPath,
    primary_present: bool,
    extras: &[PathBuf],
    cwd: &Path,
    resolve_extra: impl Fn(&Path) -> Result<PathBuf>,
) -> Result<(Vec<PathBuf>, Vec<PathBuf>)> {
    let mut by_id: BTreeMap<PathBuf, (PathBuf, bool)> = BTreeMap::new();
    if extras.is_empty() || primary_present {
        by_id.insert(
            primary_probed.id,
            (primary_probed.read, primary_probed.is_leaf_symlink),
        );
    }
    for dir in extras {
        let path = resolve_extra(dir)?;
        let probed = probe_path(&path, cwd)?;
        by_id
            .entry(probed.id)
            .and_modify(|(existing, symlink)| {
                update_reader(existing, symlink, &probed.read, probed.is_leaf_symlink);
            })
            .or_insert((probed.read, probed.is_leaf_symlink));
    }
    let ids = by_id.keys().cloned().collect();
    let readers = by_id.into_values().map(|(read, _)| read).collect();
    Ok((ids, readers))
}

fn attach_archives(
    reader_roots: &mut [Roots],
    archive_readers: &[PathBuf],
    order: &[usize],
) -> Vec<PathBuf> {
    for (&slot, archive) in order.iter().zip(archive_readers.iter()) {
        reader_roots[slot].archive = Some(archive.clone());
    }
    archive_readers.iter().skip(order.len()).cloned().collect()
}

struct CodexEntry {
    origin: Origin,
    read_sessions: PathBuf,
    sessions_symlink: bool,
    archived_by_id: BTreeMap<PathBuf, (PathBuf, bool, bool)>,
    title_index: bool,
    index_id: Option<PathBuf>,
    read_index: Option<PathBuf>,
    index_symlink: bool,
    homes: BTreeSet<PathBuf>,
}

fn insert_codex_archived(
    archived_by_id: &mut BTreeMap<PathBuf, (PathBuf, bool, bool)>,
    archived: ProbedPath,
    provisional: bool,
) {
    if provisional {
        if archived_by_id.is_empty() {
            archived_by_id.insert(archived.id, (archived.read, archived.is_leaf_symlink, true));
        }
        return;
    }
    archived_by_id.retain(|_, (_, _, existing_provisional)| !*existing_provisional);
    archived_by_id
        .entry(archived.id)
        .and_modify(|(read, sym, existing_provisional)| {
            update_reader(read, sym, &archived.read, archived.is_leaf_symlink);
            *existing_provisional = false;
        })
        .or_insert((archived.read, archived.is_leaf_symlink, false));
}

fn merge_codex_entry(
    entries: &mut BTreeMap<PathBuf, CodexEntry>,
    sessions: ProbedPath,
    archived: ProbedPath,
    index: ProbedPath,
    home: PathBuf,
    title_index: bool,
    origin: Origin,
) {
    let provisional_archived = origin == Origin::Default && !archived.exists_or_unreadable;
    if let Some(existing) = entries.get_mut(&sessions.id) {
        update_reader(
            &mut existing.read_sessions,
            &mut existing.sessions_symlink,
            &sessions.read,
            sessions.is_leaf_symlink,
        );
        existing.homes.insert(home);
        insert_codex_archived(&mut existing.archived_by_id, archived, provisional_archived);
        if !title_index {
            existing.title_index = false;
            existing.index_id = None;
            existing.read_index = None;
            existing.index_symlink = false;
        } else if existing.title_index {
            let replace_index = match (existing.origin, origin, existing.index_id.as_ref()) {
                (Origin::Default, Origin::Configured, Some(cur)) if cur != &index.id => true,
                (Origin::Configured, Origin::Default, Some(cur)) if cur != &index.id => false,
                (_, _, Some(cur)) if cur == &index.id => {
                    if let Some(read_index) = &mut existing.read_index {
                        update_reader(
                            read_index,
                            &mut existing.index_symlink,
                            &index.read,
                            index.is_leaf_symlink,
                        );
                    }
                    false
                }
                (_, _, Some(cur)) => &index.id < cur,
                (_, _, None) => true,
            };
            if replace_index {
                existing.index_id = Some(index.id);
                existing.read_index = Some(index.read);
                existing.index_symlink = index.is_leaf_symlink;
            }
        }
        if origin == Origin::Configured {
            existing.origin = Origin::Configured;
        }
    } else {
        let mut archived_by_id = BTreeMap::new();
        insert_codex_archived(&mut archived_by_id, archived, provisional_archived);
        let mut homes = BTreeSet::new();
        homes.insert(home);
        entries.insert(
            sessions.id,
            CodexEntry {
                origin,
                read_sessions: sessions.read,
                sessions_symlink: sessions.is_leaf_symlink,
                archived_by_id,
                title_index,
                index_id: title_index.then_some(index.id),
                read_index: title_index.then_some(index.read),
                index_symlink: title_index && index.is_leaf_symlink,
                homes,
            },
        );
    }
}

fn collect_codex_entries(ctx: &Context) -> Result<BTreeMap<PathBuf, CodexEntry>> {
    let primary = ctx.reader_roots();
    let extras: &[CodexStore] = &ctx.stores.codex;
    let mut entries: BTreeMap<PathBuf, CodexEntry> = BTreeMap::new();
    let sessions = probe_path(&primary.codex_sessions, &ctx.cwd)?;
    let codex_arch = probe_path(&primary.codex_archived_sessions, &ctx.cwd)?;
    let index = probe_path(&primary.codex_session_index, &ctx.cwd)?;
    if extras.is_empty()
        || sessions.exists_or_unreadable
        || codex_arch.exists_or_unreadable
        || index.exists_or_unreadable
    {
        let home = primary
            .codex_session_index
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map_or_else(|| primary.codex_sessions.clone(), Path::to_path_buf);
        merge_codex_entry(
            &mut entries,
            sessions,
            codex_arch,
            index,
            home,
            true,
            Origin::Default,
        );
    }
    for store in extras {
        let resolved = resolve_store_dir(Agent::Codex, &store.path)?;
        let sessions = probe_path(&resolved.codex_sessions, &ctx.cwd)?;
        let codex_arch = probe_path(&resolved.codex_archived_sessions, &ctx.cwd)?;
        let index = probe_path(&resolved.codex_session_index, &ctx.cwd)?;
        let home = probe_path(&store.path, &ctx.cwd)?.read;
        merge_codex_entry(
            &mut entries,
            sessions,
            codex_arch,
            index,
            home,
            store.title_index,
            Origin::Configured,
        );
    }
    Ok(entries)
}

fn resolve_codex(ctx: &Context, archives: &Archives) -> Result<ResolvedAgent> {
    let entries = collect_codex_entries(ctx)?;

    let mut ids = Vec::with_capacity(entries.len());
    let mut reader_roots = Vec::with_capacity(entries.len());
    let mut extra_codex_archived = Vec::new();
    let mut archived_prefixes = Vec::new();
    let mut protected = Vec::new();
    let mut store_dirs = Vec::new();
    for (sessions_id, entry) in entries {
        let mut archived_iter = entry.archived_by_id.into_iter();
        let (primary_archived_id, (primary_archived_read, _, _)) = archived_iter
            .next()
            .expect("codex entry always has at least one archived_sessions dir");
        let mut extra_archived_ids = Vec::new();
        for (extra_id, (extra_read, _, _)) in archived_iter {
            extra_archived_ids.push(extra_id);
            archived_prefixes.push(extra_read.clone());
            protected.push(SourceRoot::Directory(extra_read.clone()));
            store_dirs.push(extra_read.clone());
            extra_codex_archived.push((extra_read, entry.read_index.clone()));
        }
        ids.push(CodexRoot {
            sessions: sessions_id,
            archived_sessions: primary_archived_id,
            extra_archived_sessions: extra_archived_ids,
            session_index: entry.index_id,
        });
        protected.push(SourceRoot::Directory(entry.read_sessions.clone()));
        protected.push(SourceRoot::Directory(primary_archived_read.clone()));
        store_dirs.push(entry.read_sessions.clone());
        store_dirs.push(primary_archived_read.clone());
        for home in entry.homes {
            protected.push(SourceRoot::Directory(home.clone()));
            store_dirs.push(home);
        }
        if let Some(index) = &entry.read_index {
            protected.push(SourceRoot::ParentDirectory(index.clone()));
        }
        archived_prefixes.push(primary_archived_read.clone());
        let mut roots = empty_roots();
        roots.codex_sessions = entry.read_sessions;
        roots.codex_archived_sessions = primary_archived_read;
        roots.codex_session_index = entry
            .read_index
            .unwrap_or_else(|| PathBuf::from(DISABLED_CODEX_TITLE_INDEX));
        reader_roots.push(roots);
    }

    let indexed_order: Vec<usize> = (0..reader_roots.len())
        .filter(|&i| reader_roots[i].codex_session_index != Path::new(DISABLED_CODEX_TITLE_INDEX))
        .collect();
    let order = if indexed_order.is_empty() {
        (0..reader_roots.len()).collect()
    } else {
        indexed_order
    };
    let overflow_archives = attach_archives(&mut reader_roots, &archives.readers, &order);
    store_dirs.extend(archives.readers.iter().cloned());
    archived_prefixes.extend(archives.readers.iter().cloned());

    let explicit_stores = collect_explicit_stores(
        Agent::Codex,
        ctx.stores.codex.iter().map(|store| store.path.as_path()),
        &ctx.cwd,
    )?;

    Ok(ResolvedAgent {
        identity: AgentRoots::Codex {
            stores: ids,
            archives: archives.identities.clone(),
        },
        reader_roots,
        overflow_archives,
        extra_codex_archived,
        explicit_stores,
        explicit_archives: archives.explicit.clone(),
        archived_prefixes,
        protected,
        store_dirs,
    })
}

struct CursorEntry {
    chats_origin: Origin,
    read_projects: PathBuf,
    projects_symlink: bool,
    chats_id: PathBuf,
    read_chats: PathBuf,
    chats_symlink: bool,
    chats_present: bool,
}

fn insert_cursor_entry(
    by_projects: &mut BTreeMap<PathBuf, CursorEntry>,
    projects: ProbedPath,
    chats: ProbedPath,
    origin: Origin,
) {
    if let Some(existing) = by_projects.get_mut(&projects.id) {
        update_reader(
            &mut existing.read_projects,
            &mut existing.projects_symlink,
            &projects.read,
            projects.is_leaf_symlink,
        );
        if existing.chats_id == chats.id {
            update_reader(
                &mut existing.read_chats,
                &mut existing.chats_symlink,
                &chats.read,
                chats.is_leaf_symlink,
            );
            if origin == Origin::Configured {
                existing.chats_origin = Origin::Configured;
            }
            return;
        }
        let replace_chats = if existing.chats_present != chats.exists_or_unreadable {
            chats.exists_or_unreadable
        } else if existing.chats_origin != origin {
            origin == Origin::Configured
        } else {
            chats.id < existing.chats_id
        };
        if replace_chats {
            existing.chats_id = chats.id;
            existing.read_chats = chats.read;
            existing.chats_symlink = chats.is_leaf_symlink;
            existing.chats_present = chats.exists_or_unreadable;
            existing.chats_origin = origin;
        }
    } else {
        by_projects.insert(
            projects.id,
            CursorEntry {
                chats_origin: origin,
                read_projects: projects.read,
                projects_symlink: projects.is_leaf_symlink,
                chats_id: chats.id,
                read_chats: chats.read,
                chats_symlink: chats.is_leaf_symlink,
                chats_present: chats.exists_or_unreadable,
            },
        );
    }
}

fn resolve_cursor(ctx: &Context, archives: &Archives) -> Result<ResolvedAgent> {
    let primary = ctx.reader_roots();
    let extras = &ctx.stores.cursor;
    let mut by_projects: BTreeMap<PathBuf, CursorEntry> = BTreeMap::new();

    let primary_projects = probe_path(&primary.cursor_projects, &ctx.cwd)?;
    let primary_chats = probe_path(&primary.cursor_chats, &ctx.cwd)?;
    if extras.is_empty()
        || primary_projects.exists_or_unreadable
        || primary_chats.exists_or_unreadable
    {
        insert_cursor_entry(
            &mut by_projects,
            primary_projects,
            primary_chats,
            Origin::Default,
        );
    }
    for dir in extras {
        let resolved = resolve_store_dir(Agent::Cursor, dir)?;
        let projects = probe_path(&resolved.cursor_projects, &ctx.cwd)?;
        let chats = probe_path(&resolved.cursor_chats, &ctx.cwd)?;
        insert_cursor_entry(&mut by_projects, projects, chats, Origin::Configured);
    }

    let mut ids = Vec::with_capacity(by_projects.len());
    let mut reader_roots = Vec::with_capacity(by_projects.len());
    let mut protected = Vec::new();
    let mut store_dirs = Vec::new();
    for (projects_id, entry) in by_projects {
        ids.push(CursorRoot {
            projects: projects_id,
            chats: entry.chats_id,
        });
        protected.push(SourceRoot::Directory(entry.read_projects.clone()));
        protected.push(SourceRoot::Directory(entry.read_chats.clone()));
        store_dirs.push(entry.read_projects.clone());
        store_dirs.push(entry.read_chats.clone());
        let mut roots = empty_roots();
        roots.cursor_projects = entry.read_projects;
        roots.cursor_chats = entry.read_chats;
        reader_roots.push(roots);
    }

    let order: Vec<usize> = (0..reader_roots.len()).collect();
    let overflow_archives = attach_archives(&mut reader_roots, &archives.readers, &order);
    store_dirs.extend(archives.readers.iter().cloned());

    let explicit_stores =
        collect_explicit_stores(Agent::Cursor, extras.iter().map(PathBuf::as_path), &ctx.cwd)?;

    Ok(ResolvedAgent {
        identity: AgentRoots::Cursor {
            stores: ids,
            archives: archives.identities.clone(),
        },
        reader_roots,
        overflow_archives,
        extra_codex_archived: Vec::new(),
        explicit_stores,
        explicit_archives: archives.explicit.clone(),
        archived_prefixes: archives.readers.clone(),
        protected,
        store_dirs,
    })
}

fn resolve_opencode(ctx: &Context) -> Result<ResolvedAgent> {
    let primary = ctx.reader_roots();
    let extras = &ctx.stores.opencode;
    let mut entries: BTreeMap<OpencodeRoot, (PathBuf, bool, PathBuf, bool)> = BTreeMap::new();
    let mut add = |db: ProbedPath, legacy: ProbedPath| {
        let key = OpencodeRoot {
            db: db.id,
            legacy_storage: legacy.id,
        };
        entries
            .entry(key)
            .and_modify(|(e_db, e_db_sym, e_leg, e_leg_sym)| {
                update_reader(e_db, e_db_sym, &db.read, db.is_leaf_symlink);
                update_reader(e_leg, e_leg_sym, &legacy.read, legacy.is_leaf_symlink);
            })
            .or_insert((
                db.read,
                db.is_leaf_symlink,
                legacy.read,
                legacy.is_leaf_symlink,
            ));
    };

    let primary_db = probe_path(&primary.opencode_db, &ctx.cwd)?;
    let primary_legacy = probe_path(&primary.opencode_legacy_storage, &ctx.cwd)?;
    let primary_present = slugline::sources::sqlite::dependencies(&primary_db.read)
        .iter()
        .any(|path| {
            !std::fs::symlink_metadata(path)
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        })
        || primary_legacy.exists_or_unreadable;
    if extras.is_empty() || primary_present {
        add(primary_db, primary_legacy);
    }
    for dir in extras {
        let resolved = resolve_store_dir(Agent::Opencode, dir)?;
        add(
            probe_path(&resolved.opencode_db, &ctx.cwd)?,
            probe_path(&resolved.opencode_legacy_storage, &ctx.cwd)?,
        );
    }

    let mut ids = Vec::with_capacity(entries.len());
    let mut reader_roots = Vec::with_capacity(entries.len());
    let mut protected = Vec::new();
    let mut store_dirs = Vec::new();
    for (id, (db, _, legacy, _)) in entries {
        ids.push(id);
        protected.push(SourceRoot::FileWithSidecars(db.clone()));
        protected.push(SourceRoot::Directory(legacy.clone()));
        store_dirs.push(legacy.clone());
        if let Some(parent) = db.parent() {
            store_dirs.push(parent.to_path_buf());
        }
        let mut roots = empty_roots();
        roots.opencode_db = db;
        roots.opencode_legacy_storage = legacy;
        reader_roots.push(roots);
    }

    let explicit_stores = collect_explicit_stores(
        Agent::Opencode,
        extras.iter().map(PathBuf::as_path),
        &ctx.cwd,
    )?;

    Ok(ResolvedAgent {
        identity: AgentRoots::Opencode { stores: ids },
        reader_roots,
        overflow_archives: Vec::new(),
        extra_codex_archived: Vec::new(),
        explicit_stores,
        explicit_archives: Vec::new(),
        archived_prefixes: Vec::new(),
        protected,
        store_dirs,
    })
}

fn resolve_devin(ctx: &Context) -> Result<ResolvedAgent> {
    let primary = ctx.reader_roots().devin_sessions_db;
    let primary_probed = probe_path(&primary, &ctx.cwd)?;
    let primary_present = slugline::sources::sqlite::dependencies(&primary_probed.read)
        .iter()
        .any(|path| {
            !std::fs::symlink_metadata(path)
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        });
    let (ids, readers) = collect_single_path(
        primary_probed,
        primary_present,
        &ctx.stores.devin,
        &ctx.cwd,
        |dir| Ok(resolve_store_dir(Agent::Devin, dir)?.devin_sessions_db),
    )?;
    let mut reader_roots = Vec::with_capacity(readers.len());
    let mut protected = Vec::new();
    let mut store_dirs = Vec::new();
    for db in readers {
        protected.push(SourceRoot::ParentDirectory(db.clone()));
        if let Some(parent) = db.parent() {
            store_dirs.push(parent.to_path_buf());
        }
        let mut roots = empty_roots();
        roots.devin_sessions_db = db;
        reader_roots.push(roots);
    }
    let explicit_stores = collect_explicit_stores(
        Agent::Devin,
        ctx.stores.devin.iter().map(PathBuf::as_path),
        &ctx.cwd,
    )?;
    Ok(ResolvedAgent {
        identity: AgentRoots::Devin { stores: ids },
        reader_roots,
        overflow_archives: Vec::new(),
        extra_codex_archived: Vec::new(),
        explicit_stores,
        explicit_archives: Vec::new(),
        archived_prefixes: Vec::new(),
        protected,
        store_dirs,
    })
}

fn resolve_dir_agent(
    ctx: &Context,
    agent: Agent,
    extras: &[PathBuf],
    archives: &Archives,
    extract: impl Fn(&Roots) -> PathBuf,
    assign: impl Fn(&mut Roots, PathBuf),
    identity_fn: impl Fn(Vec<PathBuf>, Vec<PathBuf>) -> AgentRoots,
) -> Result<ResolvedAgent> {
    let primary = extract(&ctx.reader_roots());
    let primary_probed = probe_path(&primary, &ctx.cwd)?;
    let primary_present = primary_probed.exists_or_unreadable;
    let (ids, readers) =
        collect_single_path(primary_probed, primary_present, extras, &ctx.cwd, |dir| {
            Ok(extract(&resolve_store_dir(agent, dir)?))
        })?;
    let mut reader_roots = Vec::with_capacity(readers.len());
    let mut protected = Vec::new();
    let mut store_dirs = Vec::new();
    for path in readers {
        protected.push(SourceRoot::Directory(path.clone()));
        store_dirs.push(path.clone());
        let mut roots = empty_roots();
        assign(&mut roots, path);
        reader_roots.push(roots);
    }
    let order: Vec<usize> = (0..reader_roots.len()).collect();
    let overflow_archives = attach_archives(&mut reader_roots, &archives.readers, &order);
    store_dirs.extend(archives.readers.iter().cloned());

    let mut explicit_stores =
        collect_explicit_stores(agent, extras.iter().map(PathBuf::as_path), &ctx.cwd)?;
    if agent == Agent::Antigravity {
        for entry in &mut explicit_stores {
            if let Some(pos) = ids.iter().position(|id| id == &entry.id) {
                entry.read.clone_from(&reader_roots[pos].antigravity_data);
            }
        }
    }

    Ok(ResolvedAgent {
        identity: identity_fn(ids, archives.identities.clone()),
        reader_roots,
        overflow_archives,
        extra_codex_archived: Vec::new(),
        explicit_stores,
        explicit_archives: archives.explicit.clone(),
        archived_prefixes: archives.readers.clone(),
        protected,
        store_dirs,
    })
}

fn resolve_agent_with_archives(
    ctx: &Context,
    agent: Agent,
    archives: &Archives,
) -> Result<ResolvedAgent> {
    match agent {
        Agent::Antigravity => resolve_dir_agent(
            ctx,
            agent,
            &ctx.stores.antigravity,
            archives,
            |roots| roots.antigravity_data.clone(),
            |roots, path| roots.antigravity_data = path,
            |stores, archives| AgentRoots::Antigravity { stores, archives },
        ),
        Agent::Claude => resolve_dir_agent(
            ctx,
            agent,
            &ctx.stores.claude,
            archives,
            |roots| roots.claude_projects.clone(),
            |roots, path| roots.claude_projects = path,
            |stores, archives| AgentRoots::Claude { stores, archives },
        ),
        Agent::Codex => resolve_codex(ctx, archives),
        Agent::Cursor => resolve_cursor(ctx, archives),
        Agent::Devin => resolve_devin(ctx),
        Agent::Droid => resolve_dir_agent(
            ctx,
            agent,
            &ctx.stores.droid,
            archives,
            |roots| roots.droid_sessions.clone(),
            |roots, path| roots.droid_sessions = path,
            |stores, archives| AgentRoots::Droid { stores, archives },
        ),
        Agent::Opencode => resolve_opencode(ctx),
        Agent::Pi => resolve_dir_agent(
            ctx,
            agent,
            &ctx.stores.pi,
            archives,
            |roots| roots.pi_sessions.clone(),
            |roots, path| roots.pi_sessions = path,
            |stores, archives| AgentRoots::Pi { stores, archives },
        ),
        _ => Err(Error::InvalidArgument(format!(
            "unsupported store agent: {agent}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::context;
    use std::{fs, os::unix::fs::symlink};

    #[test]
    fn droid_and_cursor_store_dirs_use_agent_own_directory_without_trimming() {
        let droid = resolve_store_dir(Agent::Droid, Path::new("/opt/work/.factory")).unwrap();
        assert_eq!(
            droid.droid_sessions,
            PathBuf::from("/opt/work/.factory/sessions")
        );

        let cursor = resolve_store_dir(Agent::Cursor, Path::new("/opt/cursor ")).unwrap();
        assert_eq!(
            cursor.cursor_projects,
            PathBuf::from("/opt/cursor /projects")
        );
        assert_eq!(cursor.cursor_chats, PathBuf::from("/opt/cursor /chats"));

        let opencode = resolve_store_dir(Agent::Opencode, Path::new("/opt/opencode")).unwrap();
        assert_eq!(
            opencode.opencode_db,
            PathBuf::from("/opt/opencode/opencode.db")
        );
    }

    #[test]
    fn probe_path_matches_posix_for_symlink_parent_and_preserves_leaf_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let dir_a = dir.path().join("dir_a");
        let dir_b = dir.path().join("dir_b/nested");
        fs::create_dir_all(&dir_a).unwrap();
        fs::create_dir_all(&dir_b).unwrap();
        symlink(&dir_b, dir_a.join("link")).unwrap();

        let via_parent = probe_path(&dir_a.join("link/.."), dir.path()).unwrap();
        let expected_b = fs::canonicalize(dir.path().join("dir_b")).unwrap();
        assert_eq!(via_parent.id, expected_b);
        assert_eq!(via_parent.read, expected_b);
        assert!(!via_parent.is_leaf_symlink);

        let leaf = probe_path(&dir_a.join("link"), dir.path()).unwrap();
        assert_eq!(leaf.id, fs::canonicalize(&dir_b).unwrap());
        assert_eq!(leaf.read, fs::canonicalize(&dir_a).unwrap().join("link"));
        assert!(leaf.is_leaf_symlink);
    }

    #[test]
    fn store_order_and_symlink_aliases_produce_identical_identity_preferring_real_dir() {
        let dir = tempfile::tempdir().unwrap();
        let real_a = dir.path().join("real-a/.claude");
        let real_b = dir.path().join("real-b/.claude");
        fs::create_dir_all(real_a.join("projects")).unwrap();
        fs::create_dir_all(real_b.join("projects")).unwrap();
        let alias_store = dir.path().join("alias-store");
        fs::create_dir_all(&alias_store).unwrap();
        symlink(real_a.join("projects"), alias_store.join("projects")).unwrap();

        let base = context(dir.path());
        let first = base.clone().with_stores(Stores {
            claude: vec![alias_store.clone(), real_b.clone(), real_a.clone()],
            ..Stores::default()
        });
        let second = base.with_stores(Stores {
            claude: vec![real_b, real_a.clone(), alias_store],
            ..Stores::default()
        });
        let r1 = ResolvedStores::resolve(&first).unwrap();
        let r2 = ResolvedStores::resolve(&second).unwrap();
        let c1 = r1.agent(Agent::Claude).unwrap();
        let c2 = r2.agent(Agent::Claude).unwrap();
        assert_eq!(c1.identity, c2.identity);
        assert_eq!(c1.reader_roots.len(), 2);
        assert_eq!(c1.reader_roots, c2.reader_roots);
        let expected_real_projects = fs::canonicalize(real_a.join("projects")).unwrap();
        assert!(
            c1.reader_roots
                .iter()
                .any(|r| r.claude_projects == expected_real_projects)
        );
    }

    #[test]
    fn codex_merge_preserves_split_archived_sessions_and_protects_home_without_title_index() {
        let dir = tempfile::tempdir().unwrap();
        let home_a = dir.path().join("home-a");
        let home_b = dir.path().join("home-b");
        fs::create_dir_all(home_a.join("archived_sessions")).unwrap();
        fs::create_dir_all(home_b.join("sessions")).unwrap();
        fs::create_dir_all(home_b.join("archived_sessions")).unwrap();

        let roots = resolve_roots(
            dir.path(),
            &env_map(&[
                ("CODEX_HOME", home_a.to_str().unwrap()),
                (
                    "CODEX_SESSIONS_DIR",
                    home_b.join("sessions").to_str().unwrap(),
                ),
            ]),
        )
        .unwrap();
        let ctx = Context::new(
            roots,
            dir.path().join("idx"),
            dir.path().to_path_buf(),
            0,
            "UTC".into(),
        )
        .with_stores(Stores {
            codex: vec![CodexStore::without_title_index(home_b.clone())],
            ..Stores::default()
        });
        let resolved = ResolvedStores::resolve(&ctx).unwrap();
        let codex = resolved.agent(Agent::Codex).unwrap();
        let first_arch = fs::canonicalize(home_a.join("archived_sessions")).unwrap();
        let second_arch = fs::canonicalize(home_b.join("archived_sessions")).unwrap();
        assert_eq!(codex.reader_roots.len(), 1);
        assert_eq!(
            codex.reader_roots[0].codex_session_index,
            Path::new(DISABLED_CODEX_TITLE_INDEX)
        );
        assert!(codex.archived_prefixes.contains(&first_arch));
        assert!(codex.archived_prefixes.contains(&second_arch));
        assert_eq!(codex.extra_codex_archived.len(), 1);
        assert!(codex.extra_codex_archived[0].1.is_none());
        let AgentRoots::Codex { stores, .. } = &codex.identity else {
            panic!("expected Codex identity");
        };
        assert_eq!(stores.len(), 1);
        assert_eq!(stores[0].session_index, None);
        assert_eq!(stores[0].extra_archived_sessions, vec![second_arch]);
        let canon_b = fs::canonicalize(&home_b).unwrap();
        assert!(
            resolved
                .protected_roots(&ctx)
                .contains(&SourceRoot::Directory(canon_b))
        );

        let absent_home = dir.path().join("absent-codex-home");
        let split_absent = Context::new(
            resolve_roots(
                dir.path(),
                &env_map(&[
                    ("CODEX_HOME", absent_home.to_str().unwrap()),
                    (
                        "CODEX_SESSIONS_DIR",
                        home_b.join("sessions").to_str().unwrap(),
                    ),
                ]),
            )
            .unwrap(),
            dir.path().join("idx"),
            dir.path().to_path_buf(),
            0,
            "UTC".into(),
        )
        .with_stores(Stores {
            codex: vec![CodexStore::without_title_index(home_b.clone())],
            ..Stores::default()
        });
        let plain = Context::new(
            resolve_roots(&dir.path().join("empty-home"), &BTreeMap::new()).unwrap(),
            dir.path().join("idx"),
            dir.path().to_path_buf(),
            0,
            "UTC".into(),
        )
        .with_stores(Stores {
            codex: vec![CodexStore::without_title_index(home_b)],
            ..Stores::default()
        });
        let r_split = ResolvedStores::resolve(&split_absent).unwrap();
        let r_plain = ResolvedStores::resolve(&plain).unwrap();
        assert_eq!(
            r_split.agent(Agent::Codex).unwrap().identity,
            r_plain.agent(Agent::Codex).unwrap().identity
        );
        assert!(!r_split.needs_staging(Agent::Codex));
    }

    #[test]
    fn cursor_merges_primary_with_configured_store_when_xdg_config_home_differs() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let xdg = dir.path().join("xdg");
        fs::create_dir_all(home.join(".cursor/projects")).unwrap();
        fs::create_dir_all(home.join(".cursor/chats")).unwrap();
        fs::create_dir_all(&xdg).unwrap();

        let with_xdg = Context::new(
            resolve_roots(
                &home,
                &env_map(&[("XDG_CONFIG_HOME", xdg.to_str().unwrap())]),
            )
            .unwrap(),
            dir.path().join("idx"),
            dir.path().to_path_buf(),
            0,
            "UTC".into(),
        )
        .with_stores(Stores {
            cursor: vec![home.join(".cursor")],
            ..Stores::default()
        });
        let without_xdg = Context::new(
            resolve_roots(&home, &BTreeMap::new()).unwrap(),
            dir.path().join("idx"),
            dir.path().to_path_buf(),
            0,
            "UTC".into(),
        )
        .with_stores(Stores {
            cursor: vec![home.join(".cursor")],
            ..Stores::default()
        });
        let r1 = ResolvedStores::resolve(&with_xdg).unwrap();
        let r2 = ResolvedStores::resolve(&without_xdg).unwrap();
        assert_eq!(r1.agent(Agent::Cursor).unwrap().reader_roots.len(), 1);
        assert_eq!(
            r1.agent(Agent::Cursor).unwrap().identity,
            r2.agent(Agent::Cursor).unwrap().identity
        );

        let a_xdg = dir.path().join("a-xdg");
        fs::create_dir_all(a_xdg.join("cursor/chats")).unwrap();
        let store_missing_chats = dir.path().join("m-store");
        let store_with_chats = dir.path().join("z-store");
        fs::create_dir_all(&store_missing_chats).unwrap();
        fs::create_dir_all(store_with_chats.join("chats")).unwrap();
        symlink(
            home.join(".cursor/projects"),
            store_missing_chats.join("projects"),
        )
        .unwrap();
        symlink(
            home.join(".cursor/projects"),
            store_with_chats.join("projects"),
        )
        .unwrap();
        let base_roots = resolve_roots(
            &home,
            &env_map(&[("XDG_CONFIG_HOME", a_xdg.to_str().unwrap())]),
        )
        .unwrap();
        let order_a = Context::new(
            base_roots.clone(),
            dir.path().join("idx"),
            dir.path().to_path_buf(),
            0,
            "UTC".into(),
        )
        .with_stores(Stores {
            cursor: vec![store_missing_chats.clone(), store_with_chats.clone()],
            ..Stores::default()
        });
        let order_b = Context::new(
            base_roots,
            dir.path().join("idx"),
            dir.path().to_path_buf(),
            0,
            "UTC".into(),
        )
        .with_stores(Stores {
            cursor: vec![store_with_chats.clone(), store_missing_chats],
            ..Stores::default()
        });
        let ra = ResolvedStores::resolve(&order_a).unwrap();
        let rb = ResolvedStores::resolve(&order_b).unwrap();
        assert_eq!(
            ra.agent(Agent::Cursor).unwrap().identity,
            rb.agent(Agent::Cursor).unwrap().identity
        );
        assert_eq!(
            ra.agent(Agent::Cursor).unwrap().reader_roots[0].cursor_chats,
            fs::canonicalize(store_with_chats.join("chats")).unwrap()
        );
    }

    #[test]
    fn matcher_roots_pack_densely_and_never_leave_empty_cursor_chats() {
        let dir = tempfile::tempdir().unwrap();
        let extra_a = dir.path().join("extra-a");
        let extra_b = dir.path().join("extra-b");
        fs::create_dir_all(extra_a.join(".claude/projects")).unwrap();
        fs::create_dir_all(extra_b.join(".claude/projects")).unwrap();
        fs::create_dir_all(extra_a.join("archive")).unwrap();
        let ctx = context(dir.path()).with_stores(Stores {
            claude: vec![extra_a.join(".claude"), extra_b.join(".claude")],
            pi: vec![extra_a.join(".pi/agent"), extra_b.join(".pi/agent")],
            archive: vec![extra_a.join("archive")],
            ..Stores::default()
        });
        let resolved = ResolvedStores::resolve(&ctx).unwrap();
        let matchers = resolved.matcher_roots(&ctx);
        assert_eq!(matchers.len(), 3);
        assert!(
            matchers
                .iter()
                .all(|r| !r.cursor_chats.as_os_str().is_empty())
        );
    }
}
