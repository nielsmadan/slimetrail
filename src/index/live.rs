use super::{IndexSession, refresh, scrub, store};
use crate::{
    Agent, Diagnostic, Entry, ParsedSession, RawSession, Result, Session, SessionKey,
    index::cache::Resume,
    sources::{ConversationLinks, PrefixCheck, Source},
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
    retries: BTreeMap<SessionKey, RawSession>,
}

pub(crate) struct LiveSessions<T> {
    pub(crate) sessions: Vec<(Session, Option<Live<T>>)>,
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
            retries: BTreeMap::new(),
        };
        let rows = refreshed.map(|refreshed| {
            inventory.diagnostics = refreshed.status.diagnostics;
            refreshed.rows
        });
        if rows == Some(super::Rows::Unavailable) {
            return Ok(inventory);
        }
        let answered = rows == Some(super::Rows::Indexed);
        if !rebuilding || answered {
            self.visit_sessions(&mut |session| {
                inventory.sessions.insert(session.key.clone(), session);
                Ok(())
            })?;
        }
        if answered {
            return Ok(inventory);
        }
        let indexed_agents: BTreeSet<_> = inventory.sessions.keys().map(|key| key.agent).collect();
        // The registry takes an empty set for every agent.
        let readers = if agents.is_empty() {
            Vec::new()
        } else {
            super::multi::registry(&self.context, &self.resolved, agents, &self.staging.path)?
        };
        let mut files = Vec::new();
        for (i, reader) in readers.iter().enumerate() {
            let changed = inventory.reconcile(self, reader.as_ref(), rebuilding)?;
            let cold = !indexed_agents.contains(&reader.agent());
            let (mut snapshots, transcripts): (Vec<_>, Vec<_>) = changed
                .into_iter()
                .partition(|(raw, _)| raw.snapshot.is_some());
            files.extend(transcripts.into_iter().map(|raw| (i, cold, raw)));
            if cold {
                snapshots.sort_by_cached_key(|(raw, _)| recent_source(reader.as_ref(), raw));
            }
            for raw in snapshots {
                inventory.scan(self, reader.as_ref(), raw, cold, &collect, &mut admit)?;
            }
        }
        if files.iter().any(|(_, cold, _)| *cold) {
            files.sort_by_cached_key(|(i, cold, raw)| {
                (
                    !cold,
                    cold.then(|| recent_source(readers[*i].as_ref(), &raw.0)),
                )
            });
        }
        for (i, cold, raw) in files {
            inventory.scan(self, readers[i].as_ref(), raw, cold, &collect, &mut admit)?;
        }
        inventory.retries.clear();
        Ok(inventory)
    }

    /// The sessions as they are now, each with what changed since it was indexed. Agents `over_limit`
    /// keep their last state.
    pub(crate) fn live_sessions<T: Default>(
        &mut self,
        agents: &BTreeSet<Agent>,
        over_limit: &BTreeSet<Agent>,
        collect: impl Fn(&mut T, Entry),
    ) -> Result<LiveSessions<T>> {
        let agents = agents.difference(over_limit).copied().collect();
        let mut inventory = self.search_inventory(&agents, None, collect, |session, live, _| {
            Some((session, live))
        })?;
        for &agent in over_limit {
            inventory.withhold_moved(self, agent);
        }
        let sessions = inventory
            .sessions
            .into_iter()
            .map(|(key, session)| (session, inventory.changes.remove(&key)))
            .collect();
        Ok(LiveSessions {
            sessions,
            diagnostics: inventory.diagnostics,
            dirty_agents: inventory.dirty_agents,
        })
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
        index: &IndexSession,
        reader: &dyn Source,
        (raw, resume): (RawSession, Option<Resume>),
        cold: bool,
        collect: &impl Fn(&mut T, Entry),
        admit: &mut impl FnMut(Session, Live<T>, bool) -> Option<(Session, Live<T>)>,
    ) -> Result<()> {
        let mut result = parse(reader, &raw, resume.as_ref(), collect)?;
        if result.is_none()
            && let (Some(live), _) = refresh::rediscover(
                index,
                reader,
                &raw,
                &mut self.diagnostics,
                resume.is_some().then_some(&mut self.retries),
            )
            && live.key == raw.key
        {
            result = parse(reader, &live, None, collect)?;
        }
        match result {
            Some((parsed, live)) => {
                refresh::extend_diagnostics(&mut self.diagnostics, parsed.diagnostics);
                if let Some((session, live)) = admit(parsed.session, live, cold) {
                    self.changes.insert(raw.key.clone(), live);
                    self.sessions.insert(raw.key, session);
                }
            }
            None => refresh::extend_diagnostics(
                &mut self.diagnostics,
                [refresh::diagnostic(
                    raw.key.agent,
                    Some(raw.source),
                    "source_unavailable",
                    "Source could not be parsed consistently; previous entries are excluded",
                )],
            ),
        }
        Ok(())
    }

    fn reconcile(
        &mut self,
        index: &IndexSession,
        reader: &dyn Source,
        rebuilding: bool,
    ) -> Result<Vec<(RawSession, Option<Resume>)>> {
        let mut pending = Vec::new();
        let agent = reader.agent();
        let (cached, recheck) = if rebuilding {
            Default::default()
        } else {
            (
                store::cache(&index.connection, index, agent)?,
                store::rechecked(&index.connection, index, agent)?,
            )
        };
        let lookup = cached.collecting_lookup();
        let Ok(discovery) = super::inventory(
            reader,
            &index.context,
            &index.matcher_roots,
            Some(&lookup),
            None,
        ) else {
            if index.checks_ancestry(agent) {
                self.sessions.retain(|key, _| key.agent != agent);
            }
            self.withhold_moved(index, agent);
            self.diagnostics.push(refresh::diagnostic(
                agent,
                None,
                "source_unavailable",
                "Selected source could not be enumerated",
            ));
            return Ok(pending);
        };
        index.note_discovery(agent, &discovery);
        let mut discovery = discovery.discovery;
        let mut complete = refresh::note_inventory(agent, &mut discovery, &mut self.diagnostics);
        let mut seen = BTreeSet::new();
        let mut valid = Vec::with_capacity(discovery.sessions.len());
        for raw in discovery.sessions {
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
            valid.push(raw);
        }
        let mut replaced_sources = BTreeSet::new();
        for raw in valid {
            let reusable = cached.reusable(&raw, complete);
            if reusable {
                self.take_keepable(index, &raw)?;
            }
            let indexed = self
                .sessions
                .get(&raw.key)
                .is_some_and(|s| s.source == raw.source);
            if indexed && reusable {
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
            let resume = if indexed {
                cached
                    .resume_state(&raw, &recheck, complete)
                    .map(|state| Resume {
                        state,
                        check: PrefixCheck::Ends,
                    })
            } else {
                None
            };
            pending.push((raw, resume));
        }
        let gone = self.retain_current(index, agent, complete, &seen, &replaced_sources);
        if !rebuilding {
            if gone {
                self.dirty_agents.insert(agent);
            }
            self.note_new_links(index, agent, lookup.into_new_links())?;
        }
        Ok(pending)
    }

    /// Takes a row that was last kept under another list. Only a refresh brings that stamp up to date,
    /// which `forget --check` reads.
    fn take_keepable(&mut self, index: &IndexSession, raw: &RawSession) -> Result<()> {
        if !self.sessions.contains_key(&raw.key)
            && let Some(session) = index.keepable(raw)?
        {
            self.sessions.insert(raw.key.clone(), session);
            self.dirty_agents.insert(raw.key.agent);
        }
        Ok(())
    }

    /// Returns whether an indexed session is gone.
    fn retain_current(
        &mut self,
        index: &IndexSession,
        agent: Agent,
        complete: bool,
        seen: &BTreeSet<SessionKey>,
        replaced_sources: &BTreeSet<String>,
    ) -> bool {
        let before = self.sessions.len();
        let settled = complete || index.checks_ancestry(agent);
        if settled {
            self.sessions
                .retain(|key, _| key.agent != agent || seen.contains(key));
        } else if !replaced_sources.is_empty() {
            self.sessions
                .retain(|key, s| key.agent != agent || !replaced_sources.contains(&s.source));
        }
        let gone = settled && self.sessions.len() != before;
        if !complete {
            self.withhold_moved(index, agent);
        }
        gone
    }

    /// For sessions that no inventory accounts for: while drops are being cleared, no refresh removes
    /// the row of a file that moved to a listed path.
    fn withhold_moved(&mut self, index: &IndexSession, agent: Agent) {
        if !index.clearing {
            return;
        }
        let before = self.sessions.len();
        let cwd = &index.context.cwd;
        self.sessions
            .retain(|key, s| key.agent != agent || scrub::is_visible(cwd, &s.source));
        if self.sessions.len() != before {
            self.diagnostics.push(refresh::diagnostic(
                agent,
                None,
                "incomplete_inventory",
                "Sessions whose files cannot be seen are left out while deleted text is cleared from the index",
            ));
        }
    }

    fn note_new_links(
        &mut self,
        index: &IndexSession,
        agent: Agent,
        new: Vec<ConversationLinks>,
    ) -> Result<()> {
        if !self.dirty_agents.contains(&agent)
            && !scrub::storable(&index.connection, index, new)?.is_empty()
        {
            self.dirty_agents.insert(agent);
        }
        Ok(())
    }
}

fn parse<T: Default>(
    reader: &dyn Source,
    raw: &RawSession,
    resume: Option<&Resume>,
    collect: &impl Fn(&mut T, Entry),
) -> Result<Option<(ParsedSession, Live<T>)>> {
    let prefix = resume.map_or(0, |r| r.state.entries);
    let mut tail = T::default();
    let result = refresh::parse_verified(reader, raw, resume, false, &mut |entry| {
        collect(&mut tail, entry);
        Ok(())
    })?;
    Ok(result.map(|verified| (verified.parsed, Live { prefix, tail })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{RefreshOptions, sources::source_for, testing::context};
    use std::fs;

    #[test]
    fn retry_after_a_rejected_prefix_reports_each_inventory_diagnostic_once() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        let transcript = ctx.roots.codex_sessions.join("rollout.jsonl");
        let original = include_str!("../../tests/fixtures/jsonl/codex.jsonl");
        fs::create_dir_all(&ctx.roots.codex_sessions).unwrap();
        fs::write(&transcript, original).unwrap();
        let mut index = IndexSession::open(&ctx).unwrap();
        let agents = BTreeSet::from([Agent::Codex]);
        index.refresh(&agents, &RefreshOptions::QUERY).unwrap();
        let key: SessionKey = "codex:codex-canonical".parse().unwrap();
        let mut inventory = Inventory::<Vec<String>> {
            sessions: BTreeMap::from([(key.clone(), index.session(&key).unwrap().unwrap())]),
            changes: BTreeMap::new(),
            diagnostics: Vec::new(),
            dirty_agents: BTreeSet::new(),
            retries: BTreeMap::new(),
        };
        fs::write(
            &transcript,
            original.replace("needle result", "replacement text"),
        )
        .unwrap();
        fs::write(&ctx.roots.codex_archived_sessions, "invalid archive").unwrap();
        let reader = source_for(&ctx.discovery(), Agent::Codex).unwrap();
        let mut pending = inventory.reconcile(&index, reader.as_ref(), false).unwrap();
        fs::write(&ctx.roots.codex_session_index, "malformed\n").unwrap();
        inventory
            .scan(
                &index,
                reader.as_ref(),
                pending.pop().unwrap(),
                false,
                &|tail, entry| tail.push(entry.text),
                &mut |session, live, _| Some((session, live)),
            )
            .unwrap();
        let codes: Vec<_> = inventory
            .diagnostics
            .iter()
            .map(|d| d.code.as_str())
            .collect();
        assert_eq!(codes, ["source_unavailable", "malformed_metadata"]);
        let live = &inventory.changes[&key];
        assert_eq!(live.prefix, 0);
        assert!(live.tail.iter().any(|text| text == "replacement text"));
    }
}
