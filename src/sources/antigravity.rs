mod metadata;
mod native;
mod proto;
mod steps;

use super::{
    Source, sqlite, valid_id,
    value::{diagnostic, fingerprint},
};
use crate::{
    Agent, Context, Diagnostic, Discovery, DiscoveryCache, Entry, Error, Fingerprint,
    ParsedSession, PrivateSnapshot, RawSession, Result, Session, SessionKey, Timestamp,
    TitleOrigin, exclude::Guard,
};
use metadata::{Annotation, Catalog, Header, SummaryStatus};
use serde_json::json;
use std::{
    collections::BTreeSet,
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::Arc,
};

const AGENT: Agent = Agent::Antigravity;

pub struct Antigravity {
    root: PathBuf,
    staging: Option<PathBuf>,
    guard: Guard,
    now_ms: Timestamp,
}

#[derive(Clone, Debug)]
pub struct ConversationMetadata {
    header: Header,
    diagnostics: Vec<Diagnostic>,
}

struct Paths {
    database: PathBuf,
    legacy: PathBuf,
    full: PathBuf,
    compact: PathBuf,
    annotation: PathBuf,
}

fn io(path: &Path, source: std::io::Error) -> Error {
    Error::Io {
        path: path.into(),
        source,
    }
}

fn directory(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => Ok(true),
        Ok(_) => Err(io(
            path,
            std::io::Error::other("Antigravity source is not a directory"),
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(io(path, error)),
    }
}

fn regular(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(true),
        Ok(_) => Err(io(
            path,
            std::io::Error::other("Antigravity source is not a regular file"),
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(io(path, error)),
    }
}

fn shared_metadata(root: &Path) -> Vec<PathBuf> {
    sqlite::dependencies(&root.join("conversation_summaries.db"))
        .into_iter()
        .chain([
            root.join("history.jsonl"),
            root.join("cache/last_conversations.json"),
        ])
        .collect()
}

impl Paths {
    fn new(root: &Path, id: &str) -> Self {
        let logs = root.join("brain").join(id).join(".system_generated/logs");
        let conversations = root.join("conversations");
        Self {
            database: conversations.join(format!("{id}.db")),
            legacy: conversations.join(format!("{id}.pb")),
            full: logs.join("transcript_full.jsonl"),
            compact: logs.join("transcript.jsonl"),
            annotation: root.join("annotations").join(format!("{id}.pbtxt")),
        }
    }

    fn validate_logs(root: &Path, id: &str) -> Result<()> {
        let brain = root.join("brain");
        let session = brain.join(id);
        for path in [
            brain,
            session.clone(),
            session.join(".system_generated"),
            session.join(".system_generated/logs"),
        ] {
            directory(&path)?;
        }
        Ok(())
    }

    fn primary(&self, root: &Path, id: &str) -> Vec<&PathBuf> {
        let mut files = vec![&self.database, &self.legacy];
        if Self::validate_logs(root, id).is_ok() {
            files.extend([&self.full, &self.compact]);
        }
        files
    }

    fn every(&self) -> Vec<PathBuf> {
        sqlite::dependencies(&self.database)
            .into_iter()
            .chain([&self.legacy, &self.full, &self.compact, &self.annotation].map(Clone::clone))
            .collect()
    }

    fn files(&self, root: &Path, id: &str) -> Vec<PathBuf> {
        let mut files = Vec::new();
        if !directory(root).is_ok_and(|present| present) {
            return files;
        }
        if Self::validate_logs(root, id).is_ok() {
            files.extend([self.full.clone(), self.compact.clone()]);
        }
        if directory(&root.join("conversations")).is_ok() {
            files.extend(sqlite::dependencies(&self.database));
            files.push(self.legacy.clone());
        }
        if directory(&root.join("annotations")).is_ok() {
            files.push(self.annotation.clone());
        }
        files
    }

    fn dependencies(&self, root: &Path, id: &str, guard: &Guard) -> Vec<PathBuf> {
        self.files(root, id)
            .into_iter()
            .chain(
                shared_metadata(root)
                    .into_iter()
                    .filter(|path| !guard.hides(path)),
            )
            .collect()
    }

    fn source(&self, root: &Path, id: &str, known: bool) -> Result<Option<String>> {
        let mut failure = Self::validate_logs(root, id).err();
        for path in self.primary(root, id) {
            match regular(path) {
                Ok(true) => return Ok(Some(path.to_string_lossy().into_owned())),
                Ok(false) => {}
                Err(error) => failure = Some(error),
            }
        }
        if known {
            Ok(Some(sqlite::source_name(
                &root.join("conversation_summaries.db"),
                id,
            )))
        } else if let Some(error) = failure {
            Err(error)
        } else {
            Ok(None)
        }
    }

    fn local_mark(&self, root: &Path, id: &str) -> Result<Fingerprint> {
        let marks: Vec<_> = self
            .files(root, id)
            .into_iter()
            .map(|path| {
                let mark = fingerprint(std::slice::from_ref(&path))
                    .ok()
                    .map(|mark| mark.signature);
                (path, mark)
            })
            .collect();
        sqlite::change_fingerprint(&json!(marks))
    }

    fn fingerprint(
        &self,
        root: &Path,
        id: &str,
        header: &Header,
        diagnostics: &[Diagnostic],
    ) -> Result<Fingerprint> {
        let mut mark = self.local_mark(root, id)?;
        mark.title_mark =
            Some(sqlite::change_fingerprint(&json!([header, diagnostics]))?.signature);
        Ok(mark)
    }

    fn updated_at(&self, root: &Path, id: &str) -> Option<Timestamp> {
        self.files(root, id)
            .iter()
            .filter_map(|path| {
                fs::symlink_metadata(path)
                    .ok()
                    .filter(fs::Metadata::is_file)
                    .map(|meta| meta.mtime() * 1000 + meta.mtime_nsec() / 1_000_000)
            })
            .max()
    }
}

impl Antigravity {
    pub fn new(ctx: &Context) -> Self {
        Self {
            root: ctx.roots.antigravity_data.clone(),
            staging: None,
            guard: Guard::of(ctx),
            now_ms: ctx.now_ms,
        }
    }

    pub(crate) fn with_staging(ctx: &Context, staging: &Path) -> Self {
        Self {
            staging: Some(staging.into()),
            ..Self::new(ctx)
        }
    }

    fn summaries_hidden(&self) -> bool {
        self.guard.hides_any(&sqlite::dependencies(
            &self.root.join("conversation_summaries.db"),
        ))
    }

    fn summary_snapshot(&self) -> Result<Option<Arc<PrivateSnapshot>>> {
        if self.summaries_hidden() {
            return Ok(None);
        }
        let path = self.root.join("conversation_summaries.db");
        if regular(&path)? {
            sqlite::snapshot_at(&path, self.staging.as_deref()).map(|(snapshot, _)| Some(snapshot))
        } else {
            Ok(None)
        }
    }

    fn ids(&self, wanted: Option<&str>, diagnostics: &mut Vec<Diagnostic>) -> BTreeSet<String> {
        if let Some(id) = wanted {
            return if valid_id(id) {
                BTreeSet::from([id.into()])
            } else {
                BTreeSet::new()
            };
        }
        let mut ids = BTreeSet::new();
        for (dir, native) in [
            (self.root.join("conversations"), true),
            (self.root.join("brain"), false),
        ] {
            let entries = match directory(&dir) {
                Ok(false) => continue,
                Ok(true) => fs::read_dir(&dir).map_err(|error| io(&dir, error)),
                Err(error) => Err(error),
            };
            let Ok(entries) = entries else {
                diagnostics.push(diagnostic(
                    AGENT,
                    &dir,
                    "source_unavailable",
                    "Antigravity conversation files could not be enumerated",
                ));
                continue;
            };
            for entry in entries {
                let Ok(entry) = entry else {
                    diagnostics.push(diagnostic(
                        AGENT,
                        &dir,
                        "source_unavailable",
                        "Antigravity conversation files could not be enumerated",
                    ));
                    continue;
                };
                let path = entry.path();
                if !native {
                    match entry.file_type() {
                        Ok(kind) if kind.is_dir() => {}
                        Ok(_) => continue,
                        Err(_) => {
                            diagnostics.push(diagnostic(
                                AGENT,
                                &path,
                                "source_unavailable",
                                "Antigravity conversation directory could not be enumerated",
                            ));
                            continue;
                        }
                    }
                }
                let id = if native {
                    path.extension()
                        .filter(|extension| matches!(extension.to_str(), Some("db" | "pb")))
                        .and_then(|_| path.file_stem())
                } else {
                    path.file_name()
                };
                if let Some(id) = id.and_then(|id| id.to_str()).filter(|id| valid_id(id)) {
                    ids.insert(id.into());
                }
            }
        }
        ids
    }

    fn discover_where(&self, wanted: Option<&str>) -> Discovery {
        if self.guard.hides(&self.root) {
            return Discovery::left_out(AGENT, &self.guard);
        }
        let mut discovery = Discovery {
            excluded: self.guard.hides_any(&shared_metadata(&self.root)),
            ..Discovery::default()
        };
        if !directory(&self.root).unwrap_or_default() {
            discovery.diagnostics.push(diagnostic(
                AGENT,
                &self.root,
                "source_unavailable",
                "Antigravity store is missing or unreadable",
            ));
            return discovery;
        }
        let snapshot = if let Ok(snapshot) = self.summary_snapshot() {
            snapshot
        } else {
            discovery.diagnostics.push(diagnostic(
                AGENT,
                &self.root.join("conversation_summaries.db"),
                "metadata_unavailable",
                "Antigravity conversation summaries could not be snapshotted",
            ));
            None
        };
        let catalog = Catalog::load(
            &self.root,
            snapshot.as_deref(),
            wanted,
            &self.guard,
            self.now_ms,
        );
        discovery.excluded |= catalog.excluded;
        let mut ids = self.ids(wanted, &mut discovery.diagnostics);
        ids.extend(
            catalog
                .ids()
                .filter(|&id| wanted.is_none_or(|wanted| wanted == id))
                .cloned(),
        );
        for id in ids {
            let paths = Paths::new(&self.root, &id);
            if self.hidden(&paths, &id) {
                discovery.excluded = true;
                continue;
            }
            match self.candidate(&paths, id, &catalog) {
                Ok(Some(raw)) => discovery.sessions.push(raw),
                Ok(None) => {}
                Err(error) => discovery.diagnostics.push(diagnostic(
                    AGENT,
                    match &error {
                        Error::Io { path, .. } => path,
                        _ => &paths.database,
                    },
                    "source_unavailable",
                    "Antigravity conversation dependencies could not be read",
                )),
            }
        }
        if snapshot.is_none() && discovery.diagnostics.is_empty() && !self.summaries_hidden() {
            discovery.diagnostics.push(diagnostic(
                AGENT,
                &self.root.join("conversation_summaries.db"),
                "metadata_unavailable",
                "Antigravity conversation summary database is unavailable",
            ));
        }
        discovery.matches = self.guard.met();
        discovery.diagnostics.extend(catalog.diagnostics);
        discovery.advisories.extend(catalog.advisories);
        if discovery.diagnostics.is_empty() {
            discovery.complete_agents.insert(AGENT);
        }
        discovery
    }

    fn hidden(&self, paths: &Paths, id: &str) -> bool {
        self.guard.lists_id(AGENT, id) || self.guard.hides_any(&paths.every())
    }

    fn candidate(
        &self,
        paths: &Paths,
        id: String,
        catalog: &Catalog,
    ) -> Result<Option<RawSession>> {
        directory(&self.root.join("conversations"))?;
        let (annotation, annotation_failed) = read_annotation(&self.root, paths);
        let header = catalog.header(&id, annotation);
        let Some(source) =
            paths.source(&self.root, &id, header.status != SummaryStatus::Missing)?
        else {
            return Ok(None);
        };
        let mut diagnostics = Vec::new();
        if annotation_failed {
            diagnostics.push(diagnostic(
                AGENT,
                &paths.annotation,
                "malformed_metadata",
                "Antigravity conversation annotation could not be decoded",
            ));
        }
        let withheld = header.status == SummaryStatus::Missing && self.summaries_hidden();
        if header.status != SummaryStatus::Present && !withheld {
            diagnostics.push(diagnostic(
                AGENT,
                &self.root.join("conversation_summaries.db"),
                if header.status == SummaryStatus::Malformed {
                    "malformed_metadata"
                } else {
                    "metadata_unavailable"
                },
                if header.status == SummaryStatus::Malformed {
                    "Antigravity conversation summary contains invalid metadata"
                } else {
                    "Antigravity conversation summary is missing or unreadable"
                },
            ));
        }
        let fingerprint = paths.fingerprint(&self.root, &id, &header, &diagnostics)?;
        let key = SessionKey { agent: AGENT, id };
        let dependencies = paths.dependencies(&self.root, &key.id, &self.guard);
        Ok(Some(RawSession {
            key,
            source,
            dependencies,
            fingerprint,
            snapshot: None,
            antigravity_metadata: Some(ConversationMetadata {
                header,
                diagnostics,
            }),
            resume: None,
        }))
    }

    fn read_steps(
        &self,
        paths: &Paths,
        id: &str,
        header: &mut Header,
        diagnostics: &mut Vec<Diagnostic>,
        visit: &mut dyn FnMut(steps::Step) -> Result<()>,
    ) -> Result<bool> {
        let mut logs = if let Err(error) = Paths::validate_logs(&self.root, id) {
            diagnostics.push(diagnostic(
                AGENT,
                match &error {
                    Error::Io { path, .. } => path,
                    _ => &paths.full,
                },
                "source_unavailable",
                "Antigravity transcript directory could not be read",
            ));
            steps::Logs::empty(&paths.full, &paths.compact)
        } else {
            steps::Logs::read(&paths.full, &paths.compact, self.now_ms)
        };
        diagnostics.extend(logs.diagnostics());
        if regular(&paths.database)? {
            let (snapshot, _) = sqlite::snapshot_at(&paths.database, self.staging.as_deref())?;
            let connection = sqlite::open(&snapshot)?;
            let mut recheck = logs.recheck();
            if !header.summary_cwd {
                if let Ok(cwd) = native::workspace(&connection) {
                    header.cwd = cwd.or_else(|| header.cwd.take());
                } else {
                    diagnostics.push(diagnostic(
                        AGENT,
                        &paths.database,
                        "malformed_metadata",
                        "Antigravity native workspace could not be decoded",
                    ));
                    recheck = true;
                }
            }
            let read = native::read(&connection, &mut logs, visit)?;
            if read.malformed != 0 {
                diagnostics.push(diagnostic(
                    AGENT,
                    &paths.database,
                    "malformed_records",
                    &format!(
                        "Could not decode {} malformed Antigravity native steps",
                        read.malformed
                    ),
                ));
            }
            if read.missing != 0 {
                diagnostics.push(diagnostic(
                    AGENT,
                    &paths.database,
                    "unsupported_transcript",
                    &format!(
                        "Could not fully verify {} Antigravity native steps",
                        read.missing
                    ),
                ));
            }
            if read.gaps || header.count.is_some_and(|count| count != read.count) {
                diagnostics.push(diagnostic(
                    AGENT,
                    &paths.database,
                    "unsupported_transcript",
                    "Antigravity native step membership differs from the expected trajectory",
                ));
            }
            Ok(recheck)
        } else {
            let complete = logs.legacy(header.count, visit)?;
            if !complete {
                diagnostics.push(diagnostic(
                    AGENT,
                    &paths.legacy,
                    "unsupported_transcript",
                    "Antigravity conversation has incomplete or unverified transcript coverage",
                ));
            }
            Ok(logs.recheck())
        }
    }
}

fn read_annotation(root: &Path, paths: &Paths) -> (Annotation, bool) {
    directory(&root.join("annotations"))
        .and_then(|_| metadata::annotation(&paths.annotation))
        .map_or_else(
            |_| (Annotation::default(), true),
            |annotation| (annotation, false),
        )
}

impl Source for Antigravity {
    fn agent(&self) -> Agent {
        AGENT
    }

    fn discover(&self, _ctx: &Context, _previous: &DiscoveryCache) -> Result<Discovery> {
        Ok(self.discover_where(None))
    }

    fn locate(&self, _ctx: &Context, key: &SessionKey) -> Result<Discovery> {
        Ok(self.discover_where(Some(&key.id)))
    }

    fn parse(
        &self,
        raw: &RawSession,
        emit: &mut dyn FnMut(Entry) -> Result<()>,
    ) -> Result<ParsedSession> {
        if !valid_id(&raw.key.id) {
            return Err(Error::InvalidArgument(
                "invalid Antigravity conversation identity".into(),
            ));
        }
        let paths = Paths::new(&self.root, &raw.key.id);
        directory(&self.root)?;
        directory(&self.root.join("conversations"))?;
        let ConversationMetadata {
            mut header,
            mut diagnostics,
        } = raw.antigravity_metadata.clone().ok_or_else(|| {
            Error::InvalidArgument("missing discovered Antigravity metadata".into())
        })?;
        let current = paths.local_mark(&self.root, &raw.key.id)?;
        if current.signature != raw.fingerprint.signature {
            return Err(Error::InvalidArgument(
                "Antigravity source changed after discovery".into(),
            ));
        }
        let mut session = Session {
            key: raw.key.clone(),
            title_origin: header.title.as_ref().map(|_| TitleOrigin::Native),
            title: header.title.clone(),
            cwd: None,
            branch: None,
            started_at: None,
            updated_at: None,
            source_updated_at: header
                .modified
                .max(paths.updated_at(&self.root, &raw.key.id)),
            parent: header
                .parent
                .clone()
                .map(|id| SessionKey { agent: AGENT, id }),
            source: raw.source.clone(),
            archived: header.archived,
        };
        let mut index = 0;
        let content_recheck = self.read_steps(
            &paths,
            &raw.key.id,
            &mut header,
            &mut diagnostics,
            &mut |step| {
                if let Some(time) = step.time().map(jiff::Timestamp::as_millisecond) {
                    session.started_at = Some(session.started_at.map_or(time, |old| old.min(time)));
                    session.updated_at = Some(session.updated_at.map_or(time, |old| old.max(time)));
                }
                for mut entry in step.entries(&raw.key, index) {
                    if !entry.automated {
                        super::derive_title(&mut session, &entry.role, entry.kind, &entry.text);
                    }
                    entry.automated |= session.parent.is_some();
                    emit(entry)?;
                    index += 1;
                }
                Ok(())
            },
        )?;
        session.cwd = header.cwd;
        session.source_updated_at = session.source_updated_at.max(session.updated_at);
        if paths.local_mark(&self.root, &raw.key.id)? != current {
            return Err(Error::InvalidArgument(
                "Antigravity source changed during parsing".into(),
            ));
        }
        Ok(ParsedSession {
            session,
            complete: diagnostics.is_empty(),
            diagnostics,
            state: None,
            recheck: content_recheck,
        })
    }

    fn transcript<'a>(&self, raw: &'a RawSession) -> Option<&'a Path> {
        Paths::validate_logs(&self.root, &raw.key.id).ok()?;
        raw.dependencies
            .iter()
            .find(|path| {
                matches!(
                    path.file_name().and_then(|name| name.to_str()),
                    Some("transcript_full.jsonl" | "transcript.jsonl")
                ) && regular(path).is_ok_and(|present| present)
            })
            .map(PathBuf::as_path)
    }

    fn drifted(&self, raw: &RawSession) -> bool {
        Paths::new(&self.root, &raw.key.id)
            .local_mark(&self.root, &raw.key.id)
            .map_or(true, |current| {
                current.signature != raw.fingerprint.signature
            })
    }
}
