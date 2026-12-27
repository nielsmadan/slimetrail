use super::{IndexSession, lock, refresh, store};
use crate::{
    Diagnostic, DiscoveryCache, Entry, Envelope, Error, RawSession, Result, Session, SessionKey,
    index::cache::Resume,
    sources::{Inventory, PrefixCheck, Source},
};
use std::{
    fs::File,
    io::{BufReader, BufWriter, Seek},
    ops::RangeInclusive,
};

struct Staged {
    session: Session,
    diagnostics: Vec<Diagnostic>,
    prefix: u64,
    entries: File,
}

pub(super) struct ExactSource {
    pub(super) raw: Option<RawSession>,
    indexed: Option<Session>,
    pub(super) diagnostics: Vec<Diagnostic>,
    pub(super) excluded: bool,
}

impl IndexSession {
    pub(crate) fn exact_entries(
        &mut self,
        key: &SessionKey,
        bounds: Option<&RangeInclusive<u64>>,
        emit: &mut dyn FnMut(Entry) -> Result<()>,
    ) -> Result<Envelope<Session>> {
        crate::exclude::check(&self.context.exclusions, key)?;
        self.pin()?;
        let reader =
            crate::sources::source_for_in(&self.context.discovery(), key.agent, &self.staging.path)
                .ok_or_else(|| Error::InvalidArgument("unknown session agent".into()))?;
        let cached = store::cache(&self.connection, self, key.agent)?;
        let previous = &cached.discovery;
        self.mark_stale(key.agent);
        let ExactSource {
            raw,
            indexed,
            mut diagnostics,
            ..
        } = self.discover(reader.as_ref(), key, Some(previous), self.session(key)?);
        if let Some(session) = indexed.as_ref()
            && raw
                .as_ref()
                .is_none_or(|raw| refresh::reusable(raw, previous))
        {
            refresh::extend_diagnostics(
                &mut diagnostics,
                cached
                    .diagnostics
                    .get(&session.source)
                    .into_iter()
                    .flatten()
                    .cloned(),
            );
            self.visit_entries_in(key, bounds, emit)?;
            return self.exact(indexed, diagnostics);
        }
        let Some(raw) = raw else {
            return self.exact(None, diagnostics);
        };
        let resume = if indexed.is_some() {
            let rechecked = store::rechecked(&self.connection, self, key.agent)?;
            refresh::resume_state(&raw, previous, &rechecked).map(|state| Resume {
                state,
                check: PrefixCheck::Whole,
            })
        } else {
            None
        };
        self.visit_live_exact(
            reader.as_ref(),
            resume.as_ref(),
            raw,
            diagnostics,
            bounds,
            emit,
        )
    }

    fn visit_live_exact(
        &self,
        reader: &dyn Source,
        resume: Option<&Resume>,
        mut raw: RawSession,
        mut diagnostics: Vec<Diagnostic>,
        bounds: Option<&RangeInclusive<u64>>,
        emit: &mut dyn FnMut(Entry) -> Result<()>,
    ) -> Result<Envelope<Session>> {
        let mut staged = self.stage_exact(reader, &raw, resume, bounds)?;
        if staged.is_none() {
            let found = self.discover(reader, &raw.key, None, None);
            diagnostics = found.diagnostics;
            if let Some(fresh) = found.raw {
                raw = fresh;
                staged = self.stage_exact(reader, &raw, None, bounds)?;
            }
        }
        let Some(staged) = staged else {
            diagnostics.push(refresh::diagnostic(
                raw.key.agent,
                Some(raw.source),
                "source_unavailable",
                "Source could not be parsed consistently; previous entries are excluded",
            ));
            return self.exact(None, diagnostics);
        };
        if staged.prefix != 0 {
            if let Some(bounds) = bounds {
                let prefix_bounds = *bounds.start()..=(*bounds.end()).min(staged.prefix - 1);
                self.visit_entries_in(&raw.key, Some(&prefix_bounds), emit)?;
            } else {
                self.visit_entries(&raw.key, &mut |entry| {
                    if entry.index < staged.prefix {
                        emit(entry)?;
                    }
                    Ok(())
                })?;
            }
        }
        let staged_entries = serde_json::Deserializer::from_reader(BufReader::new(staged.entries));
        for entry in staged_entries.into_iter::<Entry>() {
            emit(entry?)?;
        }
        refresh::extend_diagnostics(&mut diagnostics, staged.diagnostics);
        self.exact(Some(staged.session), diagnostics)
    }

    fn exact(
        &self,
        session: Option<Session>,
        diagnostics: Vec<Diagnostic>,
    ) -> Result<Envelope<Session>> {
        match session {
            Some(session) => Ok(self.noting_unmatched(found(session, diagnostics))),
            None => {
                missing(diagnostics, self.left_out()).map(|found| self.noting_exclusions(found))
            }
        }
    }

    fn discover(
        &self,
        reader: &dyn Source,
        key: &SessionKey,
        previous: Option<&DiscoveryCache>,
        indexed: Option<Session>,
    ) -> ExactSource {
        let found = super::inventory(
            reader,
            &self.context,
            previous.map(|p| p as &dyn crate::sources::DiscoveryLookup),
            None,
        );
        if let Ok(discovery) = &found {
            self.note_discovery(key.agent, discovery);
        }
        let mut selected = select(found, key, indexed);
        if self.checks_ancestry(key.agent) && selected.raw.is_none() {
            selected.indexed = None;
        }
        selected
    }

    fn stage_exact(
        &self,
        reader: &dyn Source,
        raw: &RawSession,
        resume: Option<&Resume>,
        bounds: Option<&RangeInclusive<u64>>,
    ) -> Result<Option<Staged>> {
        // Keep entries private until parsing and the stability check both succeed.
        let file = tempfile::tempfile_in(&self.staging.path)
            .map_err(|error| lock::io(&self.staging.path, error))?;
        let mut writer = BufWriter::new(file);
        let prefix = resume.map_or(0, |r| r.state.entries);
        let Some(refresh::Verified { parsed, .. }) =
            refresh::parse_verified(reader, raw, resume, false, &mut |entry| {
                if bounds.is_some_and(|bounds| !bounds.contains(&entry.index)) {
                    return Ok(());
                }
                serde_json::to_writer(&mut writer, &entry).map_err(Error::from)
            })?
        else {
            return Ok(None);
        };
        let mut entries = writer
            .into_inner()
            .map_err(|error| lock::io(&self.staging.path, error.into_error()))?;
        entries
            .rewind()
            .map_err(|error| lock::io(&self.staging.path, error))?;
        Ok(Some(Staged {
            session: parsed.session,
            diagnostics: parsed.diagnostics,
            prefix,
            entries,
        }))
    }
}

pub(super) fn select(
    found: slugline::Result<Inventory>,
    key: &SessionKey,
    indexed: Option<Session>,
) -> ExactSource {
    let Ok(discovery) = found else {
        return ExactSource {
            raw: None,
            indexed,
            diagnostics: vec![refresh::diagnostic(
                key.agent,
                None,
                "source_unavailable",
                "Selected source could not be enumerated",
            )],
            excluded: false,
        };
    };
    let excluded = discovery.matches.left_out;
    let mut discovery = discovery.discovery;
    let mut diagnostics = Vec::new();
    let complete = refresh::note_inventory(key.agent, &mut discovery, &mut diagnostics);
    let indexed = indexed.filter(|session| {
        discovery
            .sessions
            .iter()
            .find(|raw| raw.source == session.source)
            .map_or(!complete, |raw| raw.key == *key)
    });
    let mut matches = discovery.sessions.into_iter().filter(|raw| raw.key == *key);
    let raw = matches.next();
    diagnostics.extend(matches.map(|duplicate| {
        refresh::diagnostic(
            key.agent,
            Some(duplicate.source),
            "duplicate_identity",
            "Source inventory contains an invalid or duplicate identity",
        )
    }));
    let indexed =
        indexed.filter(|session| raw.as_ref().is_none_or(|raw| raw.source == session.source));
    ExactSource {
        raw,
        indexed,
        diagnostics,
        excluded,
    }
}

pub(crate) fn not_found(excluded: bool) -> Error {
    let reason = if excluded {
        "session not found, or left out by the exclusion list"
    } else {
        "session not found"
    };
    Error::InvalidArgument(reason.into())
}

pub(super) const fn found<T>(data: T, diagnostics: Vec<Diagnostic>) -> Envelope<T> {
    Envelope {
        version: 1,
        incomplete: !diagnostics.is_empty(),
        diagnostics,
        data: Some(data),
    }
}

pub(super) fn missing<T>(diagnostics: Vec<Diagnostic>, excluded: bool) -> Result<Envelope<T>> {
    if diagnostics.is_empty() {
        return Err(not_found(excluded));
    }
    Ok(Envelope {
        version: 1,
        incomplete: true,
        diagnostics,
        data: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Agent, sources::source_for, testing::context};
    use std::fs;

    #[test]
    fn live_staging_keeps_only_window_payloads_and_collects_later_diagnostics() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path());
        fs::create_dir_all(&ctx.roots.claude_projects).unwrap();
        fs::write(
            ctx.roots.claude_projects.join("fixture.jsonl"),
            concat!(
                "{\"type\":\"user\",\"sessionId\":\"fixture\",\"message\":\"before\"}\n",
                "{\"type\":\"assistant\",\"message\":\"selected\"}\n",
                "{\"type\":\"user\",\"message\":\"after\"}\n",
                "malformed\n",
            ),
        )
        .unwrap();
        let reader = source_for(&ctx.discovery(), Agent::Claude).unwrap();
        let found = reader
            .discover_with(&ctx.discovery(), Some(&DiscoveryCache::default()))
            .unwrap();
        let raw = &found.sessions[0];
        let index = IndexSession::open(&ctx).unwrap();
        let staged = index
            .stage_exact(reader.as_ref(), raw, None, Some(&(1..=1)))
            .unwrap()
            .unwrap();
        assert_eq!(staged.diagnostics[0].code, "malformed_records");
        let staged_entries = serde_json::Deserializer::from_reader(BufReader::new(staged.entries));
        let entries = staged_entries
            .into_iter::<Entry>()
            .collect::<serde_json::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(
            (entries[0].index, entries[0].text.as_str()),
            (1, "selected")
        );
    }
}
