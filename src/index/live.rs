use super::{IndexSession, refresh, store};
use crate::{
    Agent, Diagnostic, Entry, Error, ParsedSession, RawSession, Result, Session, SessionKey,
    sources::{PrefixCheck, Resume, Source},
};
use std::collections::{BTreeMap, BTreeSet};

pub(crate) struct Live<T> {
    pub(crate) prefix: u64,
    pub(crate) tail: T,
}

pub(crate) struct Inventory<T> {
    pub(crate) sessions: BTreeMap<SessionKey, Session>,
    pub(crate) changes: BTreeMap<SessionKey, Live<T>>,
    pub(crate) diagnostics: Vec<Diagnostic>,
    pub(crate) dirty_agents: BTreeSet<Agent>,
}

impl IndexSession {
    pub(crate) fn search_inventory<T: Default>(
        &mut self,
        agents: &BTreeSet<Agent>,
        refreshed: Option<super::Refreshed>,
        collect: impl Fn(&mut T, Entry),
        mut admit: impl FnMut(Session, Live<T>, bool) -> Option<(Session, Live<T>)>,
    ) -> Result<Inventory<T>> {
        if refreshed.is_none() {
            self.refreshed.clone_from(agents);
        }
        let rebuilding = self.coverage_rebuilding()?;
        let mut inventory = Inventory {
            sessions: BTreeMap::new(),
            changes: BTreeMap::new(),
            diagnostics: Vec::new(),
            dirty_agents: BTreeSet::new(),
        };
        if let Some(super::Refreshed {
            available: false,
            status,
        }) = refreshed
        {
            inventory.diagnostics = status.diagnostics;
            return Ok(inventory);
        }
        if !rebuilding || refreshed.is_some() {
            self.visit_sessions(&mut |session| {
                inventory.sessions.insert(session.key.clone(), session);
                Ok(())
            })?;
        }
        if let Some(refreshed) = refreshed {
            inventory.diagnostics = refreshed.status.diagnostics;
            return Ok(inventory);
        }
        let indexed_agents: BTreeSet<_> = inventory.sessions.keys().map(|key| key.agent).collect();
        let readers: Vec<_> = crate::sources::registry_in(&self.context, &self.staging.path)
            .into_iter()
            .filter(|reader| agents.contains(&reader.agent()))
            .collect();
        let mut files = Vec::new();
        for (i, reader) in readers.iter().enumerate() {
            let changed = inventory.reconcile(self, reader.as_ref(), rebuilding)?;
            let cold = !indexed_agents.contains(&reader.agent());
            let (mut snapshots, transcripts): (Vec<_>, Vec<_>) =
                changed.into_iter().partition(|raw| raw.snapshot.is_some());
            files.extend(transcripts.into_iter().map(|raw| (i, cold, raw)));
            if cold {
                snapshots.sort_by_cached_key(|raw| recent_source(reader.as_ref(), raw));
            }
            for raw in snapshots {
                inventory.scan(reader.as_ref(), raw, cold, &collect, &mut admit);
            }
        }
        if files.iter().any(|(_, cold, _)| *cold) {
            files.sort_by_cached_key(|(i, cold, raw)| {
                (
                    !cold,
                    cold.then(|| recent_source(readers[*i].as_ref(), raw)),
                )
            });
        }
        for (i, cold, raw) in files {
            inventory.scan(readers[i].as_ref(), raw, cold, &collect, &mut admit);
        }
        Ok(inventory)
    }

    pub(crate) fn finish_search(
        self,
        dirty_agents: &BTreeSet<Agent>,
        observer: Option<&dyn crate::Observer>,
    ) {
        if let Some(observer) = observer
            && !dirty_agents.is_empty()
        {
            let context = self.context.clone();
            drop(self);
            observer.search_needs_refresh(&context, dirty_agents);
        }
    }
}

fn recent_source(
    reader: &dyn Source,
    raw: &RawSession,
) -> std::cmp::Reverse<Option<std::time::SystemTime>> {
    let path = reader
        .transcript(raw)
        .or_else(|| raw.dependencies.first().map(std::path::PathBuf::as_path));
    std::cmp::Reverse(path.and_then(|p| p.metadata().ok()?.modified().ok()))
}

impl<T: Default> Inventory<T> {
    fn scan(
        &mut self,
        reader: &dyn Source,
        raw: RawSession,
        cold: bool,
        collect: &impl Fn(&mut T, Entry),
        admit: &mut impl FnMut(Session, Live<T>, bool) -> Option<(Session, Live<T>)>,
    ) {
        match parse(reader, &raw, collect) {
            Ok((parsed, live)) => {
                if !parsed.complete && parsed.diagnostics.is_empty() {
                    self.diagnostics.push(refresh::diagnostic(
                        raw.key.agent,
                        Some(raw.source),
                        "partial_source",
                        "Source parsing was incomplete",
                    ));
                }
                refresh::extend_diagnostics(&mut self.diagnostics, parsed.diagnostics);
                if let Some((session, live)) = admit(parsed.session, live, cold) {
                    self.changes.insert(raw.key.clone(), live);
                    self.sessions.insert(raw.key, session);
                }
            }
            Err(_) => self.diagnostics.push(refresh::diagnostic(
                raw.key.agent,
                Some(raw.source),
                "source_unavailable",
                "Source could not be parsed consistently; previous entries are excluded",
            )),
        }
    }

    fn reconcile(
        &mut self,
        index: &IndexSession,
        reader: &dyn Source,
        rebuilding: bool,
    ) -> Result<Vec<RawSession>> {
        let mut pending = Vec::new();
        let agent = reader.agent();
        let (cached, recheck) = if rebuilding {
            Default::default()
        } else {
            (
                store::cache(&index.connection, &index.namespace, agent)?,
                store::rechecked(&index.connection, &index.namespace, agent)?,
            )
        };
        let previous = &cached.discovery;
        let Ok(discovery) = reader.discover(&index.context, previous) else {
            self.diagnostics.push(refresh::diagnostic(
                agent,
                None,
                "source_unavailable",
                "Selected source could not be enumerated",
            ));
            return Ok(pending);
        };
        index.note_discovery(agent, &discovery);
        let mut complete =
            discovery.complete_agents.contains(&agent) && discovery.diagnostics.is_empty();
        if !complete && discovery.diagnostics.is_empty() {
            self.diagnostics.push(refresh::diagnostic(
                agent,
                None,
                "incomplete_inventory",
                "Selected source inventory is incomplete",
            ));
        }
        refresh::extend_diagnostics(&mut self.diagnostics, discovery.diagnostics);
        refresh::extend_diagnostics(&mut self.diagnostics, discovery.advisories);
        let mut seen = BTreeSet::new();
        let mut replaced_sources = BTreeSet::new();
        for mut raw in discovery.sessions {
            if raw.key.agent != agent || !seen.insert(raw.key.clone()) {
                complete = false;
                self.diagnostics.push(refresh::diagnostic(
                    agent,
                    Some(raw.source),
                    "duplicate_identity",
                    "Source inventory contains an invalid or duplicate identity",
                ));
                continue;
            }
            let indexed = self
                .sessions
                .get(&raw.key)
                .is_some_and(|s| s.source == raw.source);
            if indexed && refresh::reusable(&raw, previous) {
                refresh::extend_diagnostics(
                    &mut self.diagnostics,
                    cached
                        .diagnostics
                        .get(&raw.source)
                        .into_iter()
                        .flatten()
                        .cloned(),
                );
                continue;
            }
            if !rebuilding {
                self.dirty_agents.insert(agent);
            }
            if !indexed && !self.sessions.is_empty() {
                replaced_sources.insert(raw.source.clone());
            }
            self.sessions.remove(&raw.key);
            if indexed {
                raw.resume = refresh::resume_state(&raw, previous, &recheck).map(|state| Resume {
                    state,
                    check: PrefixCheck::Ends,
                });
            }
            pending.push(raw);
        }
        if complete {
            let before = self.sessions.len();
            self.sessions
                .retain(|key, _| key.agent != agent || seen.contains(key));
            if !rebuilding && self.sessions.len() != before {
                self.dirty_agents.insert(agent);
            }
        } else if !replaced_sources.is_empty() {
            self.sessions
                .retain(|key, s| key.agent != agent || !replaced_sources.contains(&s.source));
        }
        Ok(pending)
    }
}

fn parse<T: Default>(
    reader: &dyn Source,
    raw: &RawSession,
    collect: &impl Fn(&mut T, Entry),
) -> Result<(ParsedSession, Live<T>)> {
    let read = |raw: &RawSession| {
        let path = reader.transcript(raw);
        let before = path.and_then(refresh::stat);
        let prefix = raw.resume.as_ref().map_or(0, |r| r.state.entries);
        let mut tail = T::default();
        let mut expected = prefix;
        let parsed = reader.parse(raw, &mut |entry| {
            refresh::advance_entry(&mut expected, entry.index)?;
            collect(&mut tail, entry);
            Ok(())
        })?;
        if parsed.session.key != raw.key
            || parsed.session.source != raw.source
            || path.is_some_and(|p| {
                !before
                    .as_ref()
                    .is_some_and(|b| refresh::stable(b, refresh::stat(p).as_ref()))
            })
        {
            return Err(Error::InvalidArgument(
                "Source changed while searching".into(),
            ));
        }
        Ok((parsed, Live { prefix, tail }))
    };
    match read(raw) {
        Err(_) if raw.resume.is_some() => read(&raw.without_resume()),
        result => result,
    }
}
